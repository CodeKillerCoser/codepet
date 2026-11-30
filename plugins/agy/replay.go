package main

import (
	"errors"
	"fmt"
)

func (p *provider) getConversation(params object) (object, error) {
	resource := obj(params["conversation"])
	if e := p.refreshNative(resource, false); e != nil {
		return nil, e
	}
	p.mu.Lock()
	c, e := p.conversationLocked(resource)
	a := p.client
	p.mu.Unlock()
	if e != nil {
		return nil, e
	}
	c.op.Lock()
	defer c.op.Unlock()
	if a != nil {
		if e = p.loadHistory(c, a); e != nil {
			return nil, e
		}
	} else if len(c.Items) == 0 && c.Native.Steps > 0 {
		return nil, protocolError("not_ready", "start agy to read native conversation history")
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.historyLocked(params)
}

// loadHistory is called under the conversation operation lock. ACP replays
// native content without running another inference or inventing a user prompt.
func (p *provider) loadHistory(c *conversation, a *acpClient) error {
	p.mu.Lock()
	if c.active != nil || c.Native.ID == "" || c.HistoryStamp == c.Native.Stamp {
		p.mu.Unlock()
		return nil
	}
	if c.Native.Active && len(c.Items) > 0 {
		p.mu.Unlock()
		return nil
	}
	if c.Native.Active {
		p.mu.Unlock()
		return protocolError("conversation_busy", "native conversation is executing outside this Provider")
	}
	sid := str(obj(c.Value["resource"])["nativeResourceId"])
	cwd := str(c.Value["workspaceRoot"])
	stamp := c.Native.Stamp
	if cwd == "" {
		cwd = p.dataDir
	}
	if c.Loaded == a.generation {
		p.mu.Unlock()
		if _, e := callShort(a, "session/close", object{"sessionId": sid}); e != nil {
			return e
		}
		p.mu.Lock()
	}
	c.Loaded = a.generation
	c.replay = make([]object, 0)
	p.mu.Unlock()
	result, e := callShort(a, "session/load", object{"sessionId": sid, "cwd": cwd, "mcpServers": []any{}})
	p.mu.Lock()
	defer p.mu.Unlock()
	updates := c.replay
	c.replay = nil
	if e != nil {
		c.Loaded = ""
		return e
	}
	if result["sessionId"] != nil && result["sessionId"] != sid {
		return errors.New("ACP loaded a different native session")
	}
	p.rebuildHistoryLocked(c, updates)
	actual := object{}
	if model := str(obj(result["models"])["currentModelId"]); model != "" {
		actual["model"] = object{"kind": "flat", "modelId": model}
	}
	if selection, err := normalizeSelection(obj(p.capabilities["turnSend"]), actual, obj(c.Value["selection"])); err == nil {
		c.Value["selection"] = selection
		if x := selection["accessModeId"]; x != nil {
			c.Value["permissionLevel"] = x
		}
		if x := obj(selection["model"])["modelId"]; x != nil {
			c.Value["model"] = x
		}
	}
	c.HistoryStamp = stamp
	return p.saveLocked()
}
func (p *provider) rebuildHistoryLocked(c *conversation, updates []object) {
	oldTurns := map[string]object{}
	own := map[string]bool{}
	for _, a := range c.Accepted {
		own[a.TurnID] = true
	}
	for _, t := range c.Turns {
		oldTurns[str(obj(t["resource"])["nativeResourceId"])] = t
	}
	shadow := &conversation{Route: c.Route, Value: c.Value, Items: []object{}, Turns: []object{}, silent: true}
	ordinal := -1
	segmentRole := ""
	var current object
	segmentID := ""
	segmentIndex := 0
	ensureTurn := func() {
		if current != nil {
			return
		}
		ordinal++
		var tid string
		if ordinal < len(c.NativeTurnIDs) {
			tid = c.NativeTurnIDs[ordinal]
		} else {
			tid = "acp-history-" + digest([]any{c.Value["resource"], ordinal})[:32]
			c.NativeTurnIDs = append(c.NativeTurnIDs, tid)
		}
		current = object{"resource": routed(c.Route, tid), "conversation": c.Value["resource"], "status": "completed"}
		shadow.Turns = append(shadow.Turns, current)
		shadow.active = &activeTurn{value: current}
		segmentIndex = 0
	}
	for _, u := range updates {
		kind := str(u["sessionUpdate"])
		if kind == "user_message_chunk" {
			if segmentRole != "user" {
				current = nil
				segmentID = ""
			}
			ensureTurn()
		} else if kind == "agent_message_chunk" || kind == "agent_thought_chunk" || kind == "tool_call" || kind == "tool_call_update" {
			ensureTurn()
		} else {
			continue
		}
		switch kind {
		case "user_message_chunk", "agent_message_chunk", "agent_thought_chunk":
			role, itemKind, contentKind := "assistant", "message", "text"
			if kind == "user_message_chunk" {
				role = "user"
			}
			if kind == "agent_thought_chunk" {
				role = "reasoning"
				itemKind = "reasoning"
				contentKind = "reasoning-summary"
			}
			item := findItem(shadow, segmentID)
			if item == nil || segmentRole != role {
				segmentIndex++
				id := str(obj(current["resource"])["nativeResourceId"]) + fmt.Sprintf("-replay-%d", segmentIndex)
				if role == "user" {
					id = str(obj(current["resource"])["nativeResourceId"]) + "-user"
				}
				item = messageItem(shadow, current, id, itemKind, role, "")
				shadow.Items = append(shadow.Items, item)
				segmentID = id
			}
			nativeContent := obj(u["content"])
			contents := array(item["contents"])
			if nativeContent["type"] == "text" {
				block := obj(contents[0])
				block["kind"] = contentKind
				block["text"] = str(block["text"]) + str(nativeContent["text"])
			} else {
				item["contents"] = append(contents, object{"contentId": segmentID + fmt.Sprint("-content-", len(contents)), "kind": "structured-json", "value": clone(nativeContent)})
			}
			segmentRole = role
		case "tool_call", "tool_call_update":
			segmentRole = "tool"
			segmentID = ""
			p.mapToolLocked(shadow, u)
		}
	}
	turns := []object{}
	items := []object{}
	for _, t := range shadow.Turns {
		tid := str(obj(t["resource"])["nativeResourceId"])
		source := shadow.Items
		if own[tid] && oldTurns[tid] != nil {
			t = oldTurns[tid]
			source = c.Items
		}
		turns = append(turns, t)
		for _, item := range source {
			if obj(item["turn"])["nativeResourceId"] == tid {
				items = append(items, item)
			}
		}
	}
	// A native write can lag the Provider terminal event. Never discard an
	// accepted turn that has not appeared in the replay yet.
	seen := map[string]bool{}
	for _, t := range turns {
		seen[str(obj(t["resource"])["nativeResourceId"])] = true
	}
	for _, t := range c.Turns {
		tid := str(obj(t["resource"])["nativeResourceId"])
		if own[tid] && !seen[tid] {
			turns = append(turns, t)
			for _, i := range c.Items {
				if obj(i["turn"])["nativeResourceId"] == tid {
					items = append(items, i)
				}
			}
		}
	}
	c.Turns = turns
	c.Items = items
}
