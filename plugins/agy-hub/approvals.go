package main

import (
	"fmt"
	"strings"
)

type hubApproval struct {
	value            object
	turn             *activeTurn
	conversation     *conversation
	index            int
	trajectory, kind string
	spec, step       object
	sending          bool
}

func approvalAnswer(kind string, spec, step object, allow bool) object {
	switch kind {
	case "permission":
		return object{"allow": allow, "scope": "PERMISSION_SCOPE_ONCE"}
	case "filePermission":
		return object{"allow": allow, "scope": "PERMISSION_SCOPE_ONCE", "absolutePathUri": spec["absolutePathUri"]}
	case "runCommand":
		cmd := obj(step["runCommand"])
		text := firstText(str(cmd["proposedCommandLine"]), str(cmd["commandLine"]))
		return object{"confirm": allow, "proposedCommandLine": text, "submittedCommandLine": text}
	case "approvalInteraction", "readUrlContent", "mcp":
		return object{"confirm": allow}
	default:
		return nil
	}
}
func (p *provider) observeApprovalsLocked(c *conversation, t *activeTurn, trajectory string, steps []any) {
	waiting := false
	unsupported := false
	seen := map[string]bool{}
	for index, raw := range steps {
		step := obj(raw)
		if step["status"] != "CORTEX_STEP_STATUS_WAITING" {
			continue
		}
		for kind, v := range obj(step["requestedInteraction"]) {
			spec := obj(v)
			if approvalAnswer(kind, spec, step, false) == nil {
				unsupported = true
				continue
			}
			id := fmt.Sprintf("%s-approval-%d", trajectory, index)
			seen[id] = true
			if old := p.approvals[id]; old != nil {
				if old.value["status"] == "pending" {
					waiting = true
				}
				continue
			}
			waiting = true
			title := firstText(str(spec["actionDescription"]), str(obj(step["runCommand"])["proposedCommandLine"]), str(obj(step["runCommand"])["commandLine"]), str(spec["absolutePathUri"]), kind)
			val := object{"resource": routed(c.Route, id), "conversation": c.Value["resource"], "turn": t.value["resource"], "kind": "tool", "title": title, "status": "pending", "decisions": []string{"approve", "deny"}, "requestedAt": now()}
			reason := str(spec["reason"])
			if reason != "" {
				val["description"] = reason
			}
			p.approvals[id] = &hubApproval{value: val, turn: t, conversation: c, index: index, trajectory: trajectory, kind: kind, spec: spec, step: step}
			p.emit("event.approvalRequested", object{"approval": val})
		}
	}
	for id, a := range p.approvals {
		if a.turn == t && !seen[id] && !a.sending && a.value["status"] == "pending" {
			p.expireApprovalLocked(a)
		}
	}
	status := "running"
	if waiting {
		status = "waiting-approval"
	} else if unsupported {
		status = "waiting-user-input"
	}
	if c.Value["status"] != status {
		turnStatus := status
		if unsupported && !waiting {
			turnStatus = "running"
		}
		t.value["status"] = turnStatus
		c.Value["status"] = status
		p.bumpActivityLocked(c)
		p.emit("event.turnUpserted", object{"turn": t.value})
		p.emit("event.conversationUpserted", object{"conversation": c.Value})
	}
}
func (p *provider) expireApprovalLocked(a *hubApproval) {
	a.value["status"] = "expired"
	a.value["resolvedAt"] = now()
	p.emit("event.approvalResolved", object{"approval": a.value})
}
func (p *provider) resolveApproval(params object) (object, error) {
	ref := obj(params["approval"])
	decision := str(params["decision"])
	if decision != "approve" && decision != "deny" {
		return nil, invalid("Hub offers one-time approval or denial")
	}
	p.mu.Lock()
	a := p.approvals[str(ref["nativeResourceId"])]
	if a == nil || routeKey(ref) != routeKey(a.conversation.Route) {
		p.mu.Unlock()
		return nil, protocolError("stale_approval", "unknown Hub approval")
	}
	if a.value["decision"] == decision {
		out := clone(a.value)
		p.mu.Unlock()
		return object{"approval": out}, nil
	}
	if a.conversation.active != a.turn || a.sending || a.value["status"] != "pending" {
		p.mu.Unlock()
		return nil, protocolError("stale_approval", "Hub approval is no longer available")
	}
	a.sending = true
	sid := str(obj(a.conversation.Value["resource"])["nativeResourceId"])
	request := object{"cascadeId": sid, "interaction": object{"trajectoryId": a.trajectory, "stepIndex": a.index, a.kind: approvalAnswer(a.kind, a.spec, a.step, decision == "approve")}}
	p.mu.Unlock()
	_, e := a.turn.client.short("HandleCascadeUserInteraction", request)
	p.mu.Lock()
	defer p.mu.Unlock()
	a.sending = false
	if e != nil {
		if a.value["status"] == "pending" {
			p.expireApprovalLocked(a)
		}
		return nil, e
	}
	if decision == "approve" {
		a.value["status"] = "approved"
	} else {
		a.value["status"] = "denied"
	}
	a.value["decision"] = decision
	a.value["resolvedAt"] = now()
	p.emit("event.approvalResolved", object{"approval": a.value})
	return object{"approval": clone(a.value)}, nil
}
func toolItem(c *conversation, t object, id string, step object) object {
	meta := obj(step["metadata"])
	native := obj(meta["toolCall"])
	kind := strings.TrimPrefix(str(step["type"]), "CORTEX_STEP_TYPE_")
	if len(native) == 0 && kind != "RUN_COMMAND" && kind != "MCP_TOOL" {
		return nil
	}
	title := firstText(str(native["name"]), strings.ToLower(kind))
	input := object{}
	output := ""
	category := "other"
	if cmd := obj(step["runCommand"]); len(cmd) > 0 {
		title = "Run command"
		category = "command"
		input["command"] = firstText(str(cmd["commandLine"]), str(cmd["proposedCommandLine"]))
		output = firstText(str(cmd["combinedOutput"]), str(cmd["combinedOutputSnapshot"]))
	}
	if m := obj(step["mcpTool"]); len(m) > 0 {
		title = firstText(str(obj(m["toolCall"])["name"]), str(m["serverName"]), title)
		output = str(m["resultString"])
	}
	status := "running"
	switch step["status"] {
	case "CORTEX_STEP_STATUS_DONE":
		status = "completed"
	case "CORTEX_STEP_STATUS_ERROR":
		status = "failed"
	case "CORTEX_STEP_STATUS_CANCELED", "CORTEX_STEP_STATUS_INTERRUPTED":
		status = "interrupted"
	case "CORTEX_STEP_STATUS_WAITING", "CORTEX_STEP_STATUS_QUEUED", "CORTEX_STEP_STATUS_PENDING":
		status = "pending"
	}
	tool := object{"callId": firstText(str(native["id"]), id), "name": title, "category": category, "origin": object{"kind": "server", "name": "Antigravity Hub"}, "input": object{"kind": "structured", "value": input}}
	if status == "completed" {
		contents := []any{}
		if output != "" {
			contents = append(contents, object{"contentId": id + "-output", "kind": "output", "text": output})
		}
		tool["outcome"] = object{"kind": "success", "content": contents}
	}
	return object{"resource": routed(c.Route, id), "conversation": c.Value["resource"], "turn": t["resource"], "kind": "tool", "title": title, "status": status, "tool": tool}
}
