package main

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
)

func (p *provider) startInstance(params object) (object, error) {
	p.lifecycle.Lock()
	defer p.lifecycle.Unlock()
	p.mu.Lock()
	i, e := p.instanceLocked(obj(params["route"]))
	if e != nil {
		p.mu.Unlock()
		return nil, e
	}
	if p.stopping {
		p.mu.Unlock()
		return nil, errors.New("Provider stopping")
	}
	if i.value["status"] == "ready" && p.client != nil {
		v := clone(i.value)
		p.mu.Unlock()
		return object{"instance": v}, nil
	}
	i.value["status"] = "starting"
	p.emit("event.instanceStatusChanged", object{"instance": i.value})
	a := p.client
	configured := str(i.settings["agyExecutable"])
	data := p.dataDir
	p.mu.Unlock()
	createdNew := a == nil
	if a == nil {
		var executable string
		executable, e = resolveAgy(configured)
		if e == nil {
			a, e = launchACP(executable, p.onUpdate, p.onRequest, p.onClosed)
		}
		if e == nil {
			p.mu.Lock()
			p.client = a
			p.mu.Unlock()
			var session object
			session, e = callShort(a, "session/new", object{"cwd": data, "mcpServers": []any{}})
			if e == nil {
				sid := str(session["sessionId"])
				if sid == "" {
					e = errors.New("ACP session/new returned no sessionId")
				} else {
					capabilities := nativeCapabilities(session)
					p.mu.Lock()
					p.capabilities = capabilities
					p.mu.Unlock()
					_, e = callShort(a, "session/close", object{"sessionId": sid})
				}
			}
		}
	} else if configured != "" && configured != a.cmd.Path {
		e = invalid("all instances share one agy executable")
	}
	p.mu.Lock()
	if e != nil {
		i.value["status"] = "error"
		p.emit("event.instanceStatusChanged", object{"instance": i.value})
		p.mu.Unlock()
		if a != nil && createdNew {
			p.mu.Lock()
			p.client = nil
			p.mu.Unlock()
			a.close()
		}
		return nil, fmt.Errorf("start agy ACP: %w", e)
	}
	i.value["status"] = "ready"
	i.generation = newID()
	i.value["capabilities"] = p.capabilities
	i.value["harness"] = object{"id": "agy", "displayName": "Antigravity CLI", "version": obj(a.info["agentInfo"])["version"]}
	p.emit("event.instanceStatusChanged", object{"instance": i.value})
	v := clone(i.value)
	p.mu.Unlock()
	p.startInventoryPoll()
	return object{"instance": v}, nil
}
func nativeCapabilities(session object) object {
	selection := object{"accessMode": permissionChoices()}
	nativeModels := obj(session["models"])
	models := []any{}
	for _, v := range array(nativeModels["availableModels"]) {
		m := obj(v)
		models = append(models, object{"id": m["modelId"], "displayName": m["name"]})
	}
	if len(models) > 0 {
		selection["modelCatalog"] = object{"kind": "flat", "models": models, "defaultSelection": object{"kind": "flat", "modelId": nativeModels["currentModelId"]}}
	}
	cap := object{"methods": []any{"project.list", "project.get", "project.create", "conversation.active.list", "conversation.unread.list", "conversation.markRead", "conversation.search", "conversation.create", "conversation.get", "conversation.list", "conversation.releaseInteraction", "turn.start", "turn.interrupt", "approval.resolve"}, "extensions": []any{}, "turnSend": selection, "conversationCreate": object{"supportsTitle": true, "selection": selection, "workspaceMode": object{"options": []any{object{"id": "local", "displayName": "Local folder"}}, "defaultId": "local"}}}
	cap["conversationListQuery"] = object{"updatedAfter": true, "ids": true, "orderedIds": true}
	cap["revision"] = "agy-v2-" + digest(cap)[:20]
	return cap
}
func (p *provider) stopInstance(params object, destroy bool) (object, error) {
	p.lifecycle.Lock()
	defer p.lifecycle.Unlock()
	route := obj(params["route"])
	p.mu.Lock()
	i, e := p.instanceLocked(route)
	if e != nil {
		p.mu.Unlock()
		return nil, e
	}
	i.value["status"] = "stopped"
	a := p.client
	needsClose := true
	type cancellation struct {
		sid    string
		active *activeTurn
	}
	cancels := []cancellation{}
	for _, c := range p.conversations {
		if routeKey(c.Route) == routeKey(route) && c.active != nil {
			c.active.interrupt = true
			cancels = append(cancels, cancellation{str(obj(c.Value["resource"])["nativeResourceId"]), c.active})
		}
	}
	for _, other := range p.instances {
		if other != i && other.value["status"] == "ready" {
			needsClose = false
		}
	}
	if needsClose {
		p.client = nil
	}
	p.emit("event.instanceStatusChanged", object{"instance": i.value})
	v := clone(i.value)
	if destroy {
		delete(p.instances, routeKey(route))
	}
	p.mu.Unlock()
	if a != nil {
		if needsClose {
			a.close()
		} else {
			for _, cancel := range cancels {
				cancel.active.sendMu.Lock()
				_ = a.notify("session/cancel", object{"sessionId": cancel.sid})
				cancel.active.sendMu.Unlock()
			}
		}
	}
	returnVal := object{"instance": v}
	if destroy {
		returnVal = object{"destroyed": true}
	}
	return returnVal, nil
}
func (p *provider) onClosed(a *acpClient) {
	p.mu.Lock()
	defer p.mu.Unlock()
	for _, c := range p.conversations {
		if c.active != nil && c.active.client == a {
			p.finishLocked(c, "failed", errors.New("agy ACP process exited; accepted input was not retried"))
		}
		if c.Loaded == a.generation {
			c.Loaded = ""
		}
	}
	if p.client == a {
		p.client = nil
		for _, i := range p.instances {
			if i.value["status"] == "ready" {
				i.value["status"] = "error"
				p.emit("event.instanceStatusChanged", object{"instance": i.value})
			}
		}
	}
}
func normalizeSelection(cap, input, previous object) (object, error) {
	out := clone(previous)
	if out == nil {
		out = object{}
	}
	for k, v := range input {
		switch k {
		case "accessModeId", "model":
			out[k] = v
		default:
			return nil, invalid("unsupported selection dimension: " + k)
		}
	}
	access := obj(cap["accessMode"])
	if len(access) > 0 {
		id := str(out["accessModeId"])
		if id == "" {
			id = str(access["defaultId"])
		}
		found := false
		for _, v := range array(access["options"]) {
			o := obj(v)
			if o["id"] == id && o["disabled"] != true {
				found = true
			}
		}
		if !found {
			return nil, invalid("unsupported permission mode: " + id)
		}
		out["accessModeId"] = id
	} else if out["accessModeId"] != nil {
		return nil, invalid("permission selection unavailable")
	}
	models := obj(cap["modelCatalog"])
	if len(models) > 0 {
		selected := obj(out["model"])
		if len(selected) == 0 {
			selected = clone(obj(models["defaultSelection"]))
		}
		found := false
		for _, v := range array(models["models"]) {
			m := obj(v)
			if m["id"] == selected["modelId"] && m["disabled"] != true {
				found = true
			}
		}
		if selected["kind"] != "flat" || !found {
			return nil, invalid("unsupported model selection")
		}
		out["model"] = selected
	} else if out["model"] != nil {
		return nil, invalid("model selection unavailable")
	}
	return out, nil
}
func applySelection(a *acpClient, sid string, selection object) error {
	if model := str(obj(selection["model"])["modelId"]); model != "" {
		if _, e := callShort(a, "session/set_model", object{"sessionId": sid, "modelId": model}); e != nil {
			return e
		}
	}
	return nil
}
func (p *provider) ensureLoaded(c *conversation, a *acpClient) error {
	p.mu.Lock()
	loaded := c.Loaded == a.generation
	sid := str(obj(c.Value["resource"])["nativeResourceId"])
	cwd := str(c.Value["workspaceRoot"])
	p.mu.Unlock()
	if loaded {
		return nil
	}
	caps := obj(obj(a.info["agentCapabilities"])["sessionCapabilities"])
	if _, ok := caps["resume"]; !ok {
		return protocolError("unsupported", "agy must support session/resume to restore without replaying history")
	}
	result, e := callShort(a, "session/resume", object{"sessionId": sid, "cwd": cwd, "mcpServers": []any{}})
	if e != nil {
		return e
	}
	if result["sessionId"] != nil && result["sessionId"] != sid {
		return errors.New("ACP resumed a different session")
	}
	p.mu.Lock()
	c.Loaded = a.generation
	p.mu.Unlock()
	return nil
}
func (p *provider) createConversation(params object) (object, error) {
	p.lifecycle.Lock()
	defer p.lifecycle.Unlock()
	route := obj(params["route"])
	p.mu.Lock()
	i, e := p.instanceLocked(route)
	if e != nil {
		p.mu.Unlock()
		return nil, e
	}
	a := p.client
	if a == nil || i.value["status"] != "ready" {
		p.mu.Unlock()
		return nil, protocolError("not_ready", "agy instance is not ready")
	}
	selectionInput := object{"accessModeId": params["permissionLevel"]}
	if v := params["model"]; v != nil {
		selectionInput["model"] = object{"kind": "flat", "modelId": v}
	}
	if params["reasoningEffort"] != nil || (params["workspaceMode"] != nil && params["workspaceMode"] != "local") || params["extension"] != nil {
		p.mu.Unlock()
		return nil, invalid("workspaceMode, extension and separate reasoningEffort are unavailable; choose a model slug with its thinking level")
	}
	selection, e := normalizeSelection(obj(p.capabilities["turnSend"]), selectionInput, object{})
	p.mu.Unlock()
	if e != nil {
		return nil, e
	}
	projectID := ""
	if params["project"] != nil {
		projectRef := obj(params["project"])
		if routeKey(projectRef) != routeKey(route) {
			return nil, invalid("project route mismatch")
		}
		projectID = str(projectRef["nativeResourceId"])
		project, err := p.localProject(projectID)
		if err != nil {
			return nil, err
		}
		roots := array(project["roots"])
		if len(roots) == 0 {
			return nil, invalid("project has no local root")
		}
		supplied := str(params["workspaceRoot"])
		if supplied == "" {
			params = clone(params)
			params["workspaceRoot"] = obj(roots[0])["path"]
		} else {
			allowed := false
			for _, root := range roots {
				if filepath.Clean(str(obj(root)["path"])) == filepath.Clean(supplied) {
					allowed = true
				}
			}
			if !allowed {
				return nil, invalid("workspaceRoot is not a root of the selected project")
			}
		}
	}
	cwd := str(params["workspaceRoot"])
	if cwd == "" {
		cwd, _ = os.UserHomeDir()
	}
	if !filepath.IsAbs(cwd) {
		return nil, invalid("workspaceRoot must be absolute")
	}
	stat, e := os.Stat(cwd)
	if e != nil {
		return nil, e
	}
	if !stat.IsDir() {
		return nil, invalid("workspaceRoot is not a directory")
	}
	var native object
	var nativeState nativeConversation
	if projectID != "" {
		key := routeKey(route) + "/conversation/" + newID()
		p.mu.Lock()
		_, e = p.beginOperationLocked(key, digest(params))
		p.mu.Unlock()
		if e != nil {
			return nil, e
		}
		nativeState, e = p.bootstrap(a.cmd.Path, cwd, projectID, false, key)
		if e != nil {
			return nil, e
		}
		native, e = callShort(a, "session/resume", object{"sessionId": nativeState.ID, "cwd": cwd, "mcpServers": []any{}})
	} else {
		native, e = callShort(a, "session/new", object{"cwd": cwd, "mcpServers": []any{}})
	}
	if e != nil {
		return nil, e
	}
	sid := str(native["sessionId"])
	if sid == "" {
		return nil, errors.New("ACP returned no sessionId")
	}
	if e = applySelection(a, sid, selection); e != nil {
		_, _ = callShort(a, "session/close", object{"sessionId": sid})
		return nil, e
	}
	title := str(params["title"])
	if title == "" {
		title = "Antigravity conversation"
	}
	value := object{"resource": routed(route, sid), "project": nil, "title": title, "status": "idle", "createdAt": now(), "updatedAt": now(), "workspaceRoot": cwd, "selection": selection, "permissionLevel": selection["accessModeId"]}
	if projectID != "" {
		value["project"] = routed(route, projectID)
	}
	if m := obj(selection["model"]); len(m) > 0 {
		value["model"] = m["modelId"]
	}
	c := &conversation{Route: clone(route), Value: value, Items: []object{}, Turns: []object{}, Accepted: map[string]acceptedTurn{}, Loaded: a.generation, Native: nativeState, Activity: 1, LocalTitle: params["title"] != nil}
	p.mu.Lock()
	defer p.mu.Unlock()
	key := conversationKey(route, sid)
	if p.conversations[key] != nil {
		return nil, errors.New("duplicate native session ID")
	}
	p.conversations[key] = c
	if e = p.saveLocked(); e != nil {
		delete(p.conversations, key)
		return nil, e
	}
	p.publishActivityLocked(c)
	p.emit("event.conversationUpserted", object{"conversation": value})
	return object{"conversation": clone(value)}, nil
}
func (p *provider) acquire(params object) (object, error) {
	if params["force"] == true {
		return nil, protocolError("unsupported", "forced takeover is unavailable")
	}
	p.mu.Lock()
	c, e := p.conversationLocked(obj(params["conversation"]))
	a := p.client
	if e == nil {
		i, _ := p.instanceLocked(c.Route)
		if i.value["status"] != "ready" {
			e = protocolError("not_ready", "instance is stopped")
		}
	}
	p.mu.Unlock()
	if e != nil {
		return nil, e
	}
	if a == nil {
		return nil, protocolError("not_ready", "agy not running")
	}
	c.op.Lock()
	defer c.op.Unlock()
	if e = p.loadHistory(c, a); e != nil {
		return nil, e
	}
	if e = p.ensureLoaded(c, a); e != nil {
		return nil, e
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	sel, e := normalizeSelection(obj(p.capabilities["turnSend"]), object{}, obj(c.Value["selection"]))
	if e != nil {
		return nil, e
	}
	if !reflect.DeepEqual(sel, c.Value["selection"]) {
		c.Value["selection"] = sel
		if e = p.saveLocked(); e != nil {
			return nil, e
		}
	}
	return object{"selection": clone(sel)}, nil
}
