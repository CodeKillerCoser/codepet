package main

import (
	"encoding/json"
	"fmt"
)

func (p *provider) findNativeLocked(a *acpClient, sid string) *conversation {
	for _, c := range p.conversations {
		if obj(c.Value["resource"])["nativeResourceId"] == sid && c.Loaded == a.generation {
			return c
		}
	}
	return nil
}
func findItem(c *conversation, id string) object {
	for _, i := range c.Items {
		if obj(i["resource"])["nativeResourceId"] == id {
			return i
		}
	}
	return nil
}
func (p *provider) onUpdate(a *acpClient, params object) {
	p.mu.Lock()
	defer p.mu.Unlock()
	c := p.findNativeLocked(a, str(params["sessionId"]))
	if c != nil && c.replay != nil {
		c.replay = append(c.replay, clone(obj(params["update"])))
		return
	}
	if c == nil || c.active == nil || c.active.client != a {
		return
	}
	update := obj(params["update"])
	switch str(update["sessionUpdate"]) {
	case "agent_message_chunk", "agent_thought_chunk":
		content := obj(update["content"])
		if content["type"] != "text" {
			return
		}
		text := str(content["text"])
		if text == "" {
			return
		}
		kind, contentKind := "message", "text"
		if update["sessionUpdate"] == "agent_thought_chunk" {
			kind = "reasoning"
			contentKind = "reasoning-summary"
		}
		item := findItem(c, c.active.segment)
		if item == nil || item["kind"] != kind {
			id := str(obj(c.active.value["resource"])["nativeResourceId"]) + "-" + newID()
			item = messageItem(c, c.active.value, id, kind, "assistant", "")
			item["status"] = "running"
			obj(array(item["contents"])[0])["kind"] = contentKind
			c.Items = append(c.Items, item)
			c.active.segment = id
		}
		block := obj(array(item["contents"])[0])
		block["text"] = str(block["text"]) + text
		itemID := str(obj(item["resource"])["nativeResourceId"])
		// Bound each delta without splitting a UTF-8 sequence.
		for len(text) > 0 {
			end := len(text)
			if end > 64*1024 {
				end = 64 * 1024
				for end > 0 && (text[end]&0xc0) == 0x80 {
					end--
				}
			}
			p.emit("event.turnOutputDelta", object{"turn": full(c.Route, str(obj(c.active.value["resource"])["nativeResourceId"])), "conversation": full(c.Route, str(obj(c.Value["resource"])["nativeResourceId"])), "itemId": itemID, "contentId": block["contentId"], "kind": contentKind, "delta": text[:end]})
			text = text[end:]
		}
	case "tool_call", "tool_call_update":
		c.active.segment = ""
		p.mapToolLocked(c, update)
	case "plan":
		c.active.segment = ""
		id := str(obj(c.active.value["resource"])["nativeResourceId"]) + "-plan"
		b, _ := json.Marshal(update["entries"])
		item := findItem(c, id)
		if item == nil {
			item = messageItem(c, c.active.value, id, "reasoning", "", string(b))
			c.Items = append(c.Items, item)
		} else {
			obj(array(item["contents"])[0])["text"] = string(b)
		}
		p.emit("event.conversationItemUpserted", object{"item": item})
		// Config, command and usage updates don't terminate an ACP v1 turn. The
		// session/prompt response is the authoritative completion signal.
	}
}
func toolCategory(native string) string {
	switch native {
	case "execute":
		return "command"
	case "read":
		return "read"
	case "edit", "delete", "move":
		return "write"
	case "search":
		return "search"
	case "fetch":
		return "web"
	case "think":
		return "agent"
	default:
		return "other"
	}
}
func (p *provider) mapToolLocked(c *conversation, u object) {
	callID := str(u["toolCallId"])
	if callID == "" {
		return
	}
	id := str(obj(c.active.value["resource"])["nativeResourceId"]) + "-tool-" + callID
	item := findItem(c, id)
	if item == nil {
		title := str(u["title"])
		if title == "" {
			title = "agy tool"
		}
		item = object{"resource": routed(c.Route, id), "conversation": c.Value["resource"], "turn": c.active.value["resource"], "kind": "tool", "title": title, "status": "pending", "tool": object{"callId": callID, "name": title, "category": toolCategory(str(u["kind"])), "origin": object{"kind": "server", "name": "Antigravity CLI"}, "input": object{"kind": "structured", "value": object{}}}}
		c.Items = append(c.Items, item)
	}
	tool := obj(item["tool"])
	if title := str(u["title"]); title != "" {
		item["title"] = title
		tool["name"] = title
	}
	if kind := str(u["kind"]); kind != "" {
		tool["category"] = toolCategory(kind)
	}
	if input, ok := u["rawInput"]; ok {
		value, ok := input.(map[string]any)
		if !ok {
			value = object{"value": input}
		}
		tool["input"] = object{"kind": "structured", "value": value}
	}
	if status := str(u["status"]); status != "" {
		switch status {
		case "pending":
			item["status"] = "pending"
		case "in_progress":
			item["status"] = "running"
		case "completed":
			item["status"] = "completed"
		case "failed":
			item["status"] = "failed"
		default:
			item["status"] = "unknown"
		}
	}
	meta := obj(item["_meta"])
	if meta["acp"] == nil {
		meta["acp"] = object{}
	}
	native := obj(meta["acp"])
	for _, key := range []string{"content", "rawOutput", "locations"} {
		if value, ok := u[key]; ok {
			native[key] = value
		}
	}
	item["_meta"] = meta
	if item["status"] == "completed" || item["status"] == "failed" {
		content := []any{}
		if value, ok := native["content"]; ok {
			b, _ := json.Marshal(value)
			content = append(content, object{"contentId": id + "-output", "kind": "output", "text": string(b)})
		}
		if value, ok := native["rawOutput"]; ok {
			b, _ := json.Marshal(value)
			content = append(content, object{"contentId": id + "-raw", "kind": "output", "text": string(b)})
		}
		outcome := object{"kind": "success", "content": content}
		if item["status"] == "failed" {
			outcome["kind"] = "failure"
			outcome["error"] = object{"message": "agy tool failed"}
		}
		tool["outcome"] = outcome
	}
	if !c.silent {
		p.emit("event.conversationItemUpserted", object{"item": item})
	}
}
func (p *provider) onRequest(a *acpClient, m rpcMessage) {
	if m.Method != "session/request_permission" {
		_ = a.reply(m, nil, &rpcError{Code: -32601, Message: "client capability not supported"})
		return
	}
	p.mu.Lock()
	c := p.findNativeLocked(a, str(m.Params["sessionId"]))
	if c == nil || c.active == nil || c.active.client != a {
		p.mu.Unlock()
		_ = a.reply(m, object{"outcome": object{"outcome": "cancelled"}}, nil)
		return
	}
	choices := map[string]string{}
	for _, v := range array(m.Params["options"]) {
		o := obj(v)
		kind := str(o["kind"])
		// Code Pet's approve/deny are one-time decisions; never turn them into an
		// allow_always grant. Unsupported option kinds are not offered.
		if kind == "allow_once" {
			choices["approve"] = str(o["optionId"])
		} else if kind == "reject_once" {
			choices["deny"] = str(o["optionId"])
		}
	}
	if c.active.accessMode == autoApproveMode {
		// The explicit selection belongs to this active turn and this ACP
		// generation. Never grant allow_always or alter native global settings.
		outcome := object{"outcome": "cancelled"}
		if !c.active.interrupt && choices["approve"] != "" {
			outcome = object{"outcome": "selected", "optionId": choices["approve"]}
		}
		err := a.reply(m, object{"outcome": outcome}, nil)
		p.mu.Unlock()
		if err != nil {
			a.close()
		}
		return
	}
	decisions := []any{}
	for _, k := range []string{"approve", "deny"} {
		if choices[k] != "" {
			decisions = append(decisions, k)
		}
	}
	if len(decisions) == 0 {
		p.mu.Unlock()
		_ = a.reply(m, object{"outcome": object{"outcome": "cancelled"}}, nil)
		return
	}
	tool := obj(m.Params["toolCall"])
	title := str(tool["title"])
	if title == "" {
		title = "Approve agy tool?"
	}
	id := a.generation + "-approval-" + newID()
	value := object{"resource": routed(c.Route, id), "conversation": c.Value["resource"], "turn": c.active.value["resource"], "kind": "tool", "title": title, "description": fmt.Sprintf("%s", str(tool["kind"])), "status": "pending", "decisions": decisions, "requestedAt": now()}
	p.approvals[id] = &pendingApproval{value: value, request: m, client: a, conv: c, choices: choices}
	c.Value["status"] = "waiting-approval"
	c.active.value["status"] = "waiting-approval"
	p.bumpActivityLocked(c)
	p.emit("event.approvalRequested", object{"approval": value})
	p.emit("event.turnUpserted", object{"turn": c.active.value})
	p.emit("event.conversationUpserted", object{"conversation": c.Value})
	p.mu.Unlock()
}
func (p *provider) resolveApproval(params object) (object, error) {
	resource := obj(params["approval"])
	decision := str(params["decision"])
	p.mu.Lock()
	defer p.mu.Unlock()
	if _, e := p.instanceLocked(resource); e != nil {
		return nil, e
	}
	approval := p.approvals[str(resource["nativeResourceId"])]
	if approval == nil || routeKey(resource) != routeKey(approval.conv.Route) {
		return nil, protocolError("stale_approval", "unknown approval")
	}
	if approval.resolved {
		if approval.value["decision"] == decision {
			return object{"approval": clone(approval.value)}, nil
		}
		return nil, protocolError("stale_approval", "approval is no longer pending")
	}
	if approval.choices[decision] == "" {
		return nil, invalid("decision not offered by agy")
	}
	c := approval.conv
	if c.active == nil || c.active.client != approval.client || c.Loaded != approval.client.generation {
		return nil, protocolError("stale_approval", "approval belongs to a previous turn or process")
	}
	approval.resolved = true // Occupy before sending. Unknown writes are never retried.
	if e := approval.client.reply(approval.request, object{"outcome": object{"outcome": "selected", "optionId": approval.choices[decision]}}, nil); e != nil {
		approval.value["status"] = "expired"
		p.emit("event.approvalResolved", object{"approval": approval.value})
		return nil, e
	}
	approval.value["status"] = "approved"
	if decision == "deny" {
		approval.value["status"] = "denied"
	}
	approval.value["decision"] = decision
	approval.value["resolvedAt"] = now()
	p.emit("event.approvalResolved", object{"approval": approval.value})
	stillPending := false
	for _, other := range p.approvals {
		if other.conv == c && !other.resolved {
			stillPending = true
		}
	}
	if !stillPending {
		c.Value["status"] = "running"
		c.active.value["status"] = "running"
		p.bumpActivityLocked(c)
		p.emit("event.turnUpserted", object{"turn": c.active.value})
		p.emit("event.conversationUpserted", object{"conversation": c.Value})
	}
	return object{"approval": clone(approval.value)}, nil
}
