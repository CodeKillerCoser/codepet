package main

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"time"
)

func (p *provider) ensureLoaded(c *conversation, h *hubClient) error {
	p.mu.Lock()
	loaded := c.Loaded == h.generation
	sid := str(obj(c.Value["resource"])["nativeResourceId"])
	p.mu.Unlock()
	if loaded {
		return nil
	}
	if _, e := h.short("LoadTrajectory", object{"cascadeId": sid}); e != nil {
		return e
	}
	p.mu.Lock()
	c.Loaded = h.generation
	p.mu.Unlock()
	return nil
}
func (h *hubClient) steps(sid string) ([]any, error) {
	meta, e := h.short("GetConversationMetadata", object{"conversationId": sid})
	if e != nil {
		return nil, e
	}
	count := int(number(meta["numSteps"]))
	steps := []any{}
	for len(steps) < count {
		r, e := h.short("GetCascadeTrajectorySteps", object{"cascadeId": sid, "stepOffset": len(steps)})
		if e != nil {
			return nil, e
		}
		next := array(r["steps"])
		if len(next) == 0 {
			return nil, errors.New("Hub history ended before the reported step count")
		}
		steps = append(steps, next...)
	}
	return steps, nil
}
func (p *provider) loadHistory(c *conversation, h *hubClient) error {
	if e := p.ensureLoaded(c, h); e != nil {
		return e
	}
	p.mu.Lock()
	sid := str(obj(c.Value["resource"])["nativeResourceId"])
	active := c.active
	p.mu.Unlock()
	if active != nil {
		return nil
	}
	steps, e := h.steps(sid)
	if e != nil {
		return e
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	if c.active == nil {
		p.historyFromSteps(c, steps, false)
	}
	return nil
}
func firstText(v ...string) string {
	for _, s := range v {
		if s != "" {
			return s
		}
	}
	return ""
}
func userText(u object) string {
	parts := []string{}
	for _, v := range array(u["items"]) {
		if s := str(obj(v)["text"]); s != "" {
			parts = append(parts, s)
		}
	}
	return firstText(strings.Join(parts, "\n"), str(u["userResponse"]), str(u["query"]))
}
func stepError(step object) string {
	details := obj(obj(step["errorMessage"])["error"])
	if len(details) == 0 {
		details = obj(step["error"])
	}
	return firstText(str(details["shortError"]), str(details["userErrorMessage"]), str(details["modelErrorMessage"]))
}

// Both snapshots and subscription frames must use the same stable item IDs.
func projectStep(c *conversation, turn object, tid, id string, step object, duplicateUser bool) object {
	u := obj(step["userInput"])
	var item object
	switch step["type"] {
	case "CORTEX_STEP_TYPE_USER_INPUT":
		itemID := tid + "-user"
		if c.Steered[str(u["clientMessageId"])] != "" || duplicateUser {
			itemID = id
		}
		item = messageItem(c, turn, itemID, "message", "user", userText(u))
	case "CORTEX_STEP_TYPE_PLANNER_RESPONSE":
		v := obj(step["plannerResponse"])
		reply := firstText(str(v["modifiedResponse"]), str(v["response"]))
		if reply != "" {
			item = messageItem(c, turn, id, "message", "assistant", reply)
		}
	case "CORTEX_STEP_TYPE_ERROR_MESSAGE":
		if msg := stepError(step); msg != "" {
			item = object{"resource": routed(c.Route, id), "conversation": c.Value["resource"], "turn": turn["resource"], "kind": "unknown", "title": msg}
			item["status"] = "failed"
			if c.active == nil || obj(c.active.value["resource"])["nativeResourceId"] != tid {
				turn["status"] = "failed"
				turn["error"] = object{"code": "hub_execution_failed", "message": msg, "retryable": false}
			}
		}
	}
	if item == nil {
		item = toolItem(c, turn, id, step)
	}
	return item
}

func (p *provider) historyFromSteps(c *conversation, steps []any, publish bool) {
	sid := str(obj(c.Value["resource"])["nativeResourceId"])
	previous := map[string]object{}
	for _, v := range c.Items {
		previous[str(obj(v["resource"])["nativeResourceId"])] = v
	}
	oldTurns := map[string]object{}
	for _, t := range c.Turns {
		oldTurns[str(obj(t["resource"])["nativeResourceId"])] = t
	}
	turns := []object{}
	items := []object{}
	seenTurns := map[string]object{}
	seenItems := map[string]bool{}
	refs := make([]stepRef, len(steps))
	var turn object
	var tid string
	for index, raw := range steps {
		step := obj(raw)
		typ := str(step["type"])
		meta := obj(step["metadata"])
		u := obj(step["userInput"])
		id := fmt.Sprintf("%s-step-%d", sid, index)
		if typ == "CORTEX_STEP_TYPE_USER_INPUT" || turn == nil {
			key := firstText(str(u["clientMessageId"]), id+"-turn")
			if mapped := c.Steered[key]; mapped != "" {
				key = mapped
			}
			if key != tid {
				tid = key
				if existing := seenTurns[key]; existing != nil {
					turn = existing
				} else {
					turn = oldTurns[key]
					if turn == nil {
						turn = object{"resource": routed(c.Route, tid), "conversation": c.Value["resource"], "status": "completed"}
						if t := millis(meta["createdAt"]); t > 0 {
							turn["startedAt"] = t
							turn["updatedAt"] = t
						}
					}
					seenTurns[key] = turn
					turns = append(turns, turn)
				}
			}
		}
		item := projectStep(c, turn, tid, id, step, seenItems[tid+"-user"])
		refs[index] = stepRef{turnID: tid, item: item}
		if item != nil {
			k := str(obj(item["resource"])["nativeResourceId"])
			if seenItems[k] {
				continue
			}
			seenItems[k] = true
			items = append(items, item)
			if publish && digest(previous[k]) != digest(item) {
				p.emit("event.conversationItemUpserted", object{"item": item})
			}
		}
	}
	if c.active != nil {
		activeID := str(obj(c.active.value["resource"])["nativeResourceId"])
		if seenTurns[activeID] == nil {
			seenTurns[activeID] = c.active.value
			turns = append(turns, c.active.value)
			if v := previous[activeID+"-user"]; v != nil && !seenItems[activeID+"-user"] {
				seenItems[activeID+"-user"] = true
				items = append(items, v)
			}
		}
	}
	// Keep receipts for accepted turns that failed locally before Hub stored a step.
	for _, t := range c.Turns {
		id := str(obj(t["resource"])["nativeResourceId"])
		if seenTurns[id] == nil && terminal(str(t["status"])) && t["error"] != nil {
			seenTurns[id] = t
			turns = append(turns, t)
			if v := previous[id+"-user"]; v != nil && !seenItems[id+"-user"] {
				seenItems[id+"-user"] = true
				items = append(items, v)
			}
		}
	}
	c.stepRefs = refs
	c.Items = items
	c.Turns = turns
}
func (p *provider) observeTurn(ctx context.Context, c *conversation, t *activeTurn, sid string) {
	updates := make(chan string, 1)
	go func() {
		for ctx.Err() == nil {
			_ = t.client.subscribe(ctx, "StreamAgentStateUpdates", object{"conversationId": sid, "subscriberId": newID()}, func(msg object) {
				update := obj(msg["update"])
				select {
				case updates <- str(update["trajectoryId"]):
				default:
				}
			})
			select {
			case <-ctx.Done():
				return
			case <-time.After(time.Second):
			}
		}
	}()
	fallback := time.NewTicker(3 * time.Second)
	defer fallback.Stop()
	trajectory := ""
	for {
		select {
		case <-ctx.Done():
			return
		case id := <-updates:
			if id != "" {
				trajectory = id
			}
		case <-fallback.C:
		}
		steps, e := t.client.steps(sid)
		p.mu.Lock()
		if ctx.Err() != nil || c.active != t {
			p.mu.Unlock()
			return
		}
		if e == nil {
			p.historyFromSteps(c, steps, true)
			if trajectory != "" {
				p.observeApprovalsLocked(c, t, trajectory, steps)
			}
		}
		p.mu.Unlock()
		select {
		case <-ctx.Done():
			return
		case <-time.After(250 * time.Millisecond):
		}
	}
}
func (h *hubClient) message(sid, id, text, model string) object {
	req := object{"cascadeId": sid, "clientMessageId": id, "items": []any{object{"text": text}}, "propagateError": true}
	h.modelsMu.RLock()
	m := h.models[model]
	h.modelsMu.RUnlock()
	if m != nil {
		req["cascadeConfig"] = object{"plannerConfig": object{"requestedModel": m}}
	}
	return req
}
func (p *provider) runPrompt(c *conversation, t *activeTurn, sid, text string) {
	t.sendMu.Lock()
	p.mu.Lock()
	if t != c.active {
		p.mu.Unlock()
		t.sendMu.Unlock()
		return
	}
	if t.interrupt {
		p.finishLocked(c, "interrupted", nil)
		p.mu.Unlock()
		t.sendMu.Unlock()
		return
	}
	tid := str(obj(t.value["resource"])["nativeResourceId"])
	p.mu.Unlock()
	streamCtx, stop := context.WithCancel(t.client.ctx)
	go p.observeTurn(streamCtx, c, t, sid)
	_, err := t.client.short("SendUserCascadeMessage", t.client.message(sid, tid, text, t.model))
	t.sendErr = err
	close(t.submitted)
	revision := t.steerRevision
	t.sendMu.Unlock()
	for {
		if err != nil {
			t.sendMu.Lock()
			break
		}
		var idle object
		idle, err = t.client.call(streamCtx, "WaitForConversationFullyIdle", object{"conversationId": sid, "inactivityTimeoutSeconds": 25, "stabilizationDurationSeconds": 1, "returnOnExecutorError": true})
		t.sendMu.Lock()
		if err != nil || (idle["timedOut"] != true && t.steerRevision == revision) {
			break
		}
		revision = t.steerRevision
		t.sendMu.Unlock()
	}
	defer t.sendMu.Unlock()
	stop()
	steps, readErr := t.client.steps(sid)
	p.mu.Lock()
	defer p.mu.Unlock()
	if c.active != t {
		return
	}
	if readErr == nil {
		p.historyFromSteps(c, steps, true)
		mine := false
		for _, v := range steps {
			s := obj(v)
			if u := obj(s["userInput"]); len(u) > 0 {
				key := str(u["clientMessageId"])
				mine = key == tid || c.Steered[key] == tid
			}
			if mine {
				if msg := stepError(s); msg != "" && err == nil {
					err = errors.New(msg)
				}
			}
		}
		if !mine && err == nil {
			err = errors.New("Hub returned idle without confirming the accepted user input")
		}
	} else if err == nil {
		err = readErr
	}
	status := "completed"
	if t.interrupt {
		status = "interrupted"
	} else if err != nil {
		status = "failed"
	}
	p.finishLocked(c, status, err)
}
func (p *provider) steer(params object) (object, error) {
	res := obj(params["conversation"])
	ref := obj(params["turn"])
	p.mu.Lock()
	c, e := p.conversationLocked(res)
	if e != nil {
		p.mu.Unlock()
		return nil, e
	}
	if routeKey(res) != routeKey(ref) {
		p.mu.Unlock()
		return nil, invalid("turn route mismatch")
	}
	msgID := str(params["clientMessageId"])
	hash := digest(params)
	if old := c.SteerAcknowledged[msgID]; old != "" {
		if old != hash {
			p.mu.Unlock()
			return nil, invalid("steering id reused with different parameters")
		}
		for _, turn := range c.Turns {
			if obj(turn["resource"])["nativeResourceId"] == ref["nativeResourceId"] {
				out := clone(turn)
				p.mu.Unlock()
				return object{"turn": out}, nil
			}
		}
	}
	t := c.active
	if t == nil || routeKey(res) != routeKey(ref) || obj(t.value["resource"])["nativeResourceId"] != ref["nativeResourceId"] {
		p.mu.Unlock()
		return nil, protocolError("stale_turn", "no matching running Hub turn")
	}
	p.mu.Unlock()
	select {
	case <-t.submitted:
	case <-t.done:
		return nil, protocolError("stale_turn", "turn already ended")
	case <-t.client.ctx.Done():
		return nil, t.client.ctx.Err()
	}
	t.sendMu.Lock()
	defer t.sendMu.Unlock()
	p.mu.Lock()
	if c.active != t || t.interrupt || t.sendErr != nil {
		p.mu.Unlock()
		return nil, protocolError("stale_turn", "turn ended or cancellation pending")
	}
	sid, id, tid := str(res["nativeResourceId"]), str(params["clientMessageId"]), str(ref["nativeResourceId"])
	if c.Steered == nil {
		c.Steered = map[string]string{}
	}
	if prior := c.Steered[id]; prior != "" {
		p.mu.Unlock()
		return nil, protocolError("result_unknown", "steering message was already submitted")
	}
	c.Steered[id] = tid
	e = p.saveLocked()
	if e != nil {
		delete(c.Steered, id)
	}
	p.mu.Unlock()
	if e != nil {
		return nil, e
	}
	req := t.client.message(sid, id, str(params["message"]), t.model)
	req["deliveryStrategy"] = "MESSAGE_DELIVERY_STRATEGY_NEXT_INVOCATION"
	if _, e = t.client.short("SendUserCascadeMessage", req); e != nil {
		return nil, e
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	t.steerRevision++
	if c.SteerAcknowledged == nil {
		c.SteerAcknowledged = map[string]string{}
	}
	c.SteerAcknowledged[id] = hash
	if e = p.saveLocked(); e != nil {
		return nil, e
	}
	return object{"turn": clone(t.value)}, nil
}
