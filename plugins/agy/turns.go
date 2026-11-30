package main

import (
	"context"
	"errors"
	"fmt"
	"time"
)

func messageItem(c *conversation, t object, id, kind, role, text string) object {
	item := object{"resource": routed(c.Route, id), "turn": t["resource"], "conversation": c.Value["resource"], "kind": kind, "status": "completed", "contents": []any{object{"contentId": id + "-content", "kind": "text", "text": text}}}
	if kind == "message" {
		item["role"] = role
	}
	return item
}
func acceptedResponse(c *conversation, t object) object {
	var user any
	tid := obj(t["resource"])["nativeResourceId"]
	for _, i := range c.Items {
		if obj(i["turn"])["nativeResourceId"] == tid && i["role"] == "user" {
			user = clone(i)
			break
		}
	}
	selection := obj(c.Value["selection"])
	for _, accepted := range c.Accepted {
		if accepted.TurnID == tid && accepted.Selection != nil {
			selection = accepted.Selection
			break
		}
	}
	return object{"accepted": true, "turn": clone(t), "userItem": user, "effectiveSelection": clone(selection)}
}
func (p *provider) startTurn(params object) (object, error) {
	resource := obj(params["conversation"])
	p.mu.Lock()
	c, e := p.conversationLocked(resource)
	p.mu.Unlock()
	if e != nil {
		return nil, e
	}
	c.op.Lock()
	defer c.op.Unlock()
	requestID := str(params["clientRequestId"])
	hash := digest(object{"input": params["input"], "selection": params["selection"]})
	p.mu.Lock()
	if old, ok := c.Accepted[requestID]; ok {
		if old.Hash != hash {
			p.mu.Unlock()
			return nil, protocolError("idempotency_conflict", "clientRequestId was already used for different input or selection")
		}
		for _, t := range c.Turns {
			if obj(t["resource"])["nativeResourceId"] == old.TurnID {
				p.publishActivityLocked(c)
				result := acceptedResponse(c, t)
				p.mu.Unlock()
				return result, nil
			}
		}
		p.mu.Unlock()
		return nil, errors.New("accepted turn is missing from storage")
	}
	if c.active != nil {
		p.mu.Unlock()
		return nil, protocolError("turn_already_active", "conversation already has an active turn")
	}
	i, _ := p.instanceLocked(resource)
	a := p.client
	if a == nil || i.value["status"] != "ready" {
		p.mu.Unlock()
		return nil, protocolError("not_ready", "agy instance is not ready")
	}
	if params["capabilityRevision"] != p.capabilities["revision"] {
		p.mu.Unlock()
		return nil, protocolError("stale_capabilities", "refresh instance capabilities before sending")
	}
	if obj(params["input"])["kind"] != "text" {
		p.mu.Unlock()
		return nil, invalid("only text input is supported")
	}
	selection, e := normalizeSelection(obj(p.capabilities["turnSend"]), obj(params["selection"]), obj(c.Value["selection"]))
	p.mu.Unlock()
	if e != nil {
		return nil, e
	}
	if e = p.loadHistory(c, a); e != nil {
		return nil, e
	}
	if e = p.ensureLoaded(c, a); e != nil {
		return nil, e
	}
	sid := str(resource["nativeResourceId"])
	if e = applySelection(a, sid, selection); e != nil {
		return nil, e
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.client != a || i.value["status"] != "ready" || p.stopping {
		return nil, protocolError("not_ready", "agy generation changed before prompt acceptance")
	}
	tid := a.generation + "-" + newID()
	t := object{"resource": routed(c.Route, tid), "conversation": c.Value["resource"], "status": "running", "startedAt": now(), "updatedAt": now()}
	user := messageItem(c, t, tid+"-user", "message", "user", str(obj(params["input"])["text"]))
	c.Turns = append(c.Turns, t)
	c.NativeTurnIDs = append(c.NativeTurnIDs, tid)
	c.Items = append(c.Items, user)
	c.Accepted[requestID] = acceptedTurn{Hash: hash, TurnID: tid, Selection: clone(selection)}
	c.Value["selection"] = selection
	c.Value["permissionLevel"] = selection["accessModeId"]
	if m := obj(selection["model"]); len(m) > 0 {
		c.Value["model"] = m["modelId"]
	}
	c.Value["status"] = "running"
	c.Value["activeTurn"] = t
	c.Value["updatedAt"] = now()
	c.active = &activeTurn{value: t, client: a, done: make(chan struct{}), accessMode: str(selection["accessModeId"])}
	c.Activity++
	if e = p.saveLocked(); e != nil {
		delete(c.Accepted, requestID)
		c.Turns = c.Turns[:len(c.Turns)-1]
		c.NativeTurnIDs = c.NativeTurnIDs[:len(c.NativeTurnIDs)-1]
		c.Activity--
		c.Items = c.Items[:len(c.Items)-1]
		c.active = nil
		delete(c.Value, "activeTurn")
		c.Value["status"] = "error"
		return nil, e
	}
	result := acceptedResponse(c, t)
	p.emit("event.conversationItemUpserted", object{"item": user})
	p.emit("event.turnUpserted", object{"turn": t})
	p.emit("event.conversationUpserted", object{"conversation": c.Value})
	active := c.active
	go p.runPrompt(c, active, sid, str(obj(params["input"])["text"]))
	return result, nil
}
func (p *provider) runPrompt(c *conversation, active *activeTurn, sid, text string) {
	active.sendMu.Lock()
	p.mu.Lock()
	if c.active != active {
		p.mu.Unlock()
		active.sendMu.Unlock()
		return
	}
	if active.interrupt {
		p.finishLocked(c, "interrupted", nil)
		p.mu.Unlock()
		active.sendMu.Unlock()
		return
	}
	p.mu.Unlock()
	wait, e := active.client.begin("session/prompt", object{"sessionId": sid, "prompt": []any{object{"type": "text", "text": text}}})
	active.sendMu.Unlock()
	var result object
	if e == nil {
		result, e = wait(context.Background())
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	if c.active != active {
		return
	}
	status := "completed"
	if e != nil {
		status = "failed"
	} else {
		switch str(result["stopReason"]) {
		case "end_turn", "stop_sequence":
		case "cancelled":
			status = "interrupted"
		case "max_tokens":
			status = "failed"
			e = errors.New("agy reached its output token limit")
		default:
			status = "failed"
			e = fmt.Errorf("agy stopped with unrecognized reason %q", str(result["stopReason"]))
		}
	}
	p.finishLocked(c, status, e)
}
func (p *provider) finishLocked(c *conversation, status string, cause error) {
	active := c.active
	if active == nil {
		return
	}
	t := active.value
	tid := obj(t["resource"])["nativeResourceId"]
	for _, item := range c.Items {
		if obj(item["turn"])["nativeResourceId"] == tid && (item["status"] == "running" || item["status"] == "pending") {
			itemStatus := status
			if item["kind"] == "tool" && status == "completed" {
				itemStatus = "unknown"
			}
			item["status"] = itemStatus
			p.emit("event.conversationItemUpserted", object{"item": item})
		}
	}
	for _, a := range p.approvals {
		if a.conv == c && !a.resolved {
			a.resolved = true
			a.value["status"] = "expired"
			a.value["resolvedAt"] = now()
			_ = a.client.reply(a.request, object{"outcome": object{"outcome": "cancelled"}}, nil)
			p.emit("event.approvalResolved", object{"approval": a.value})
		}
	}
	t["status"] = status
	t["updatedAt"] = now()
	t["completedAt"] = now()
	if cause != nil {
		t["error"] = object{"code": "agy_execution_failed", "message": cause.Error(), "retryable": true}
	}
	c.Value["status"] = "idle"
	if status == "failed" {
		c.Value["status"] = "error"
	}
	c.Value["updatedAt"] = now()
	delete(c.Value, "activeTurn")
	c.active = nil
	c.Activity++
	if e := p.saveLocked(); e != nil {
		p.fatal(fmt.Errorf("save terminal state: %w", e))
		close(active.done)
		return
	}
	p.publishActivityLocked(c)
	p.emit("event.turnUpserted", object{"turn": t})
	p.emit("event.conversationUpserted", object{"conversation": c.Value})
	close(active.done)
}
func (p *provider) interrupt(params object) (object, error) {
	p.mu.Lock()
	c, e := p.conversationLocked(obj(params["conversation"]))
	if e != nil {
		p.mu.Unlock()
		return nil, e
	}
	turnRef := obj(params["turn"])
	if routeKey(turnRef) != routeKey(c.Route) {
		p.mu.Unlock()
		return nil, invalid("turn route mismatch")
	}
	var t object
	for _, candidate := range c.Turns {
		if obj(candidate["resource"])["nativeResourceId"] == turnRef["nativeResourceId"] {
			t = candidate
			break
		}
	}
	if t == nil {
		p.mu.Unlock()
		return nil, protocolError("stale_turn", "unknown turn for this conversation")
	}
	if terminal(str(t["status"])) {
		out := clone(t)
		p.mu.Unlock()
		return object{"turn": out}, nil
	}
	active := c.active
	if active == nil || active.value != nil && obj(active.value["resource"])["nativeResourceId"] != turnRef["nativeResourceId"] {
		p.mu.Unlock()
		return nil, protocolError("stale_turn", "turn no longer active")
	}
	active.interrupt = true
	sid := str(obj(c.Value["resource"])["nativeResourceId"])
	p.mu.Unlock()
	active.sendMu.Lock()
	e = active.client.notify("session/cancel", object{"sessionId": sid})
	active.sendMu.Unlock()
	if e != nil {
		return nil, e
	}
	select {
	case <-active.done:
	case <-time.After(5 * time.Second):
		return nil, protocolError("cancel_pending", "agy cancellation sent; awaiting native confirmation, other sessions remain running")
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	return object{"turn": clone(t)}, nil
}
