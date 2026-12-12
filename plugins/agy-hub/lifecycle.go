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

	p.mu.Unlock()
	createdNew := a == nil
	if a == nil {
		executable, resolveErr := resolveAgy(configured)
		if configured != "" && resolveErr != nil {
			e = resolveErr
		} else if ext := discoverExternalHub(appDataDirIDE, 0); ext != nil {
			a = attachHub(ext, executable, appDataDirIDE, p.onClosed)
		} else if resolveErr != nil {
			e = resolveErr
		} else {
			a, e = launchHub(executable, appDataDirIDE, p.onClosed)
		}
		if e == nil {
			p.mu.Lock()
			p.client = a
			p.mu.Unlock()
			var caps object
			caps, e = a.capabilities()
			if e == nil {
				p.mu.Lock()
				p.capabilities = caps
				p.mu.Unlock()
			}
		}
	} else if configured != "" && a.executable != "" && configured != a.executable {
		e = invalid("all instances share one agy executable")
	}
	p.mu.Lock()
	if e == nil && (p.client != a || a.ctx.Err() != nil || p.stopping) {
		e = errors.New("Hub stopped during startup")
	}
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
		return nil, fmt.Errorf("start agy Hub: %w", e)
	}
	i.value["status"] = "ready"
	i.generation = newID()
	i.value["capabilities"] = p.capabilities
	i.value["harness"] = object{"id": "agy-hub", "displayName": "Antigravity Hub", "version": a.version}
	p.emit("event.instanceStatusChanged", object{"instance": i.value})
	v := clone(i.value)
	p.mu.Unlock()
	p.startInventoryPoll()
	return object{"instance": v}, nil
}
func (p *provider) stopInstance(params object, destroy bool) (object, error) {
	p.lifecycle.Lock()
	defer p.lifecycle.Unlock()
	p.cliMu.Lock()
	defer p.cliMu.Unlock()
	route := obj(params["route"])
	p.mu.Lock()
	i, e := p.instanceLocked(route)
	if e != nil {
		p.mu.Unlock()
		return nil, e
	}
	i.value["status"] = "stopped"
	a := p.client
	cli := p.cliClient
	needsClose := true
	type cancellation struct {
		sid    string
		active *activeTurn
	}
	cancels := []cancellation{}
	for _, c := range p.conversations {
		if routeKey(c.Route) == routeKey(route) {
			c.desktop.release()
		}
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
		p.cliClient = nil
	}
	p.emit("event.instanceStatusChanged", object{"instance": i.value})
	v := clone(i.value)
	if destroy {
		delete(p.instances, routeKey(route))
	}
	p.mu.Unlock()
	if needsClose {
		if a != nil {
			a.close()
		}
		if cli != nil {
			cli.close()
		}
	} else {
		for _, cancel := range cancels {
			cancel.active.sendMu.Lock()
			if cancel.active.client != nil {
				_ = cancel.active.client.cancelTurn(cancel.sid)
			}
			cancel.active.sendMu.Unlock()
		}
	}
	returnVal := object{"instance": v}
	if destroy {
		returnVal = object{"destroyed": true}
	}
	return returnVal, nil
}
func (p *provider) onClosed(a *hubClient) {
	p.mu.Lock()
	for _, c := range p.conversations {
		if c.active != nil && c.active.client == a {
			p.finishLocked(c, "failed", errors.New("agy Hub process exited; accepted input was not retried"))
		}
		if c.desktop.hub == a {
			c.desktop.stop()
		}
		if c.Loaded == a.generation {
			c.Loaded = ""
		}
	}
	if p.cliClient == a {
		p.cliClient = nil
	}
	shouldRecoverExternal := false
	var fallbackExecutable string
	var fallbackModels map[string]object
	if p.client == a {
		p.client = nil
		if !a.owned && !p.stopping {
			for _, i := range p.instances {
				if i.value["status"] == "ready" {
					shouldRecoverExternal = true
					i.value["status"] = "starting"
					p.emit("event.instanceStatusChanged", object{"instance": i.value})
				}
			}
			if shouldRecoverExternal {
				fallbackExecutable = a.executable
				fallbackModels = a.cloneModels()
			}
		} else {
			for _, i := range p.instances {
				if i.value["status"] == "ready" {
					i.value["status"] = "error"
					p.emit("event.instanceStatusChanged", object{"instance": i.value})
				}
			}
		}
	}
	p.mu.Unlock()
	if shouldRecoverExternal {
		go p.recoverPrimaryHub(fallbackExecutable, fallbackModels)
	}
}

func (p *provider) recoverPrimaryHub(executable string, fallbackModels map[string]object) {
	p.lifecycle.Lock()
	defer p.lifecycle.Unlock()
	p.mu.Lock()
	if p.stopping || p.client != nil {
		p.mu.Unlock()
		return
	}
	hasRecovering := false
	configured := executable
	for _, i := range p.instances {
		if i.value["status"] == "starting" || i.value["status"] == "ready" {
			hasRecovering = true
			if configured == "" {
				configured = str(i.settings["agyExecutable"])
			}
		}
	}
	p.mu.Unlock()
	if !hasRecovering {
		return
	}
	var next *hubClient
	var err error
	resolved, resolveErr := resolveAgy(configured)
	if ext := discoverExternalHub(appDataDirIDE, 0); ext != nil {
		next = attachHub(ext, resolved, appDataDirIDE, p.onClosed)
	} else if resolveErr != nil {
		err = resolveErr
	} else {
		next, err = launchHub(resolved, appDataDirIDE, p.onClosed)
	}
	var caps object
	if err == nil && next != nil {
		var capErr error
		caps, capErr = next.capabilities()
		if capErr != nil {
			if len(fallbackModels) > 0 {
				next.setModels(fallbackModels)
			}
			caps = nil
		}
	}
	p.mu.Lock()
	if err == nil && (p.stopping || p.client != nil || next == nil || next.ctx.Err() != nil) {
		p.mu.Unlock()
		if next != nil {
			next.close()
		}
		return
	}
	if err != nil {
		for _, i := range p.instances {
			if i.value["status"] == "starting" || i.value["status"] == "ready" {
				i.value["status"] = "error"
				p.emit("event.instanceStatusChanged", object{"instance": i.value})
			}
		}
		p.mu.Unlock()
		return
	}
	p.client = next
	if caps != nil {
		p.capabilities = caps
	}
	for _, i := range p.instances {
		if i.value["status"] == "starting" || i.value["status"] == "ready" {
			i.value["status"] = "ready"
			i.value["capabilities"] = p.capabilities
			i.value["harness"] = object{"id": "agy-hub", "displayName": "Antigravity Hub", "version": next.version}
			p.emit("event.instanceStatusChanged", object{"instance": i.value})
		}
	}
	cli := p.cliClient
	models := next.cloneModels()
	p.mu.Unlock()
	if cli != nil && len(models) > 0 {
		cli.setModels(models)
	}
}
func normalizeSelection(cap, input, previous object) (object, error) {
	out := clone(previous)
	if out == nil {
		out = object{}
	}
	_, explicitAccess := input["accessModeId"]
	_, explicitModel := input["model"]
	for k, v := range input {
		switch k {
		case "accessModeId", "model":
			out[k] = v
		default:
			return nil, invalid("unsupported selection dimension: " + k)
		}
	}
	access := obj(cap["accessMode"])
	if len(access) > 0 && str(out["accessModeId"]) != "" {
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
			if explicitAccess {
				return nil, invalid("unsupported permission mode: " + id)
			}
			delete(out, "accessModeId")
		} else {
			out["accessModeId"] = id
		}
	} else if len(access) == 0 && out["accessModeId"] != nil {
		if explicitAccess {
			return nil, invalid("permission selection unavailable")
		}
		delete(out, "accessModeId")
	}
	models := obj(cap["modelCatalog"])
	if len(models) > 0 {
		selected := obj(out["model"])
		if len(selected) == 0 {
			selected = clone(obj(models["defaultSelection"]))
		}
		validModel := func(sel object) bool {
			if sel["kind"] != "flat" {
				return false
			}
			for _, v := range array(models["models"]) {
				m := obj(v)
				if m["id"] == sel["modelId"] && m["disabled"] != true {
					return true
				}
			}
			return false
		}
		if !validModel(selected) {
			if explicitModel {
				return nil, invalid("unsupported model selection")
			}
			fallback := clone(obj(models["defaultSelection"]))
			if validModel(fallback) {
				out["model"] = fallback
			} else {
				delete(out, "model")
			}
		} else {
			out["model"] = selected
		}
	} else if out["model"] != nil {
		if explicitModel {
			return nil, invalid("model selection unavailable")
		}
		delete(out, "model")
	}
	return out, nil
}

// The mobile client allocates a new path below the advertised workspace for
// a projectless conversation. Hub requires that directory to exist at startup.
func ensureWorkspace(cwd, managedRoot string) error {
	if !filepath.IsAbs(cwd) {
		return invalid("workspaceRoot must be absolute")
	}
	stat, err := os.Stat(cwd)
	if os.IsNotExist(err) {
		rel, relErr := filepath.Rel(managedRoot, cwd)
		if relErr == nil && filepath.IsLocal(rel) {
			if err = os.MkdirAll(managedRoot, 0700); err != nil {
				return err
			}
			root, err := os.OpenRoot(managedRoot)
			if err != nil {
				return err
			}
			defer root.Close()
			return root.MkdirAll(rel, 0700)
		}
	}
	if err != nil {
		return err
	}
	if !stat.IsDir() {
		return invalid("workspaceRoot is not a directory")
	}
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
	selectionInput := object{}
	if mode := str(params["permissionLevel"]); mode != "" && mode != "default" {
		selectionInput["accessModeId"] = mode
	}
	if v := params["model"]; v != nil {
		selectionInput["model"] = object{"kind": "flat", "modelId": v}
	}
	if params["reasoningEffort"] != nil || params["extension"] != nil {
		p.mu.Unlock()
		return nil, invalid("extension and separate reasoningEffort are unavailable; choose a model slug with its thinking level")
	}
	workspaceMode := str(params["workspaceMode"])
	useWorktree := false
	switch workspaceMode {
	case "", "local", "main":
	case "worktree":
		useWorktree = true
	default:
		p.mu.Unlock()
		return nil, protocolError("unsupported_workspace_mode", "Antigravity Hub does not support workspace mode "+workspaceMode)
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
		project, err := a.project(projectID)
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
	if useWorktree && cwd == "" {
		return nil, protocolError("workspace_required", "Antigravity Hub worktree mode requires a project or workspaceRoot")
	}
	if cwd == "" {
		cwd, _ = os.UserHomeDir()
	}
	if useWorktree {
		if !filepath.IsAbs(cwd) {
			return nil, protocolError("invalid_workspace_root", "Antigravity Hub worktree workspaceRoot must be an existing absolute directory")
		}
		stat, err := os.Stat(cwd)
		if err != nil || !stat.IsDir() {
			return nil, protocolError("invalid_workspace_root", "Antigravity Hub worktree workspaceRoot must be an existing absolute directory")
		}
	} else if e = ensureWorkspace(cwd, defaultWorkspaceRoot()); e != nil {
		return nil, e
	}
	req := object{"source": "CORTEX_TRAJECTORY_SOURCE_SDK", "workspaceUris": []string{fileURI(cwd)}, "backend": "BACKEND_TYPE_LOCAL"}
	if useWorktree {
		repoRoot, err := gitRepositoryRoot(cwd)
		if err != nil {
			return nil, err
		}
		if projectID != "" {
			delete(req, "workspaceUris")
			req["projectEnvConfig"] = object{"projectId": projectID, "newEnvironmentArgs": object{}}
		} else {
			wt, err := a.short("CreateWorktree", object{"repoUri": fileURI(repoRoot)})
			if err != nil {
				return nil, protocolError("worktree_create_failed", fmt.Sprintf("create Antigravity worktree: %v", err))
			}
			wtDir := localPath(str(wt["worktreeDirUri"]))
			if wtDir == "" {
				return nil, protocolError("worktree_create_failed", "Hub returned an empty worktree directory")
			}
			resolvedCwd := cwd
			if r, err := filepath.EvalSymlinks(cwd); err == nil {
				resolvedCwd = r
			}
			rel, relErr := filepath.Rel(repoRoot, filepath.Clean(resolvedCwd))
			if relErr == nil && rel != "." && filepath.IsLocal(rel) {
				wtDir = filepath.Join(wtDir, rel)
				if err = os.MkdirAll(wtDir, 0700); err != nil {
					return nil, protocolError("worktree_create_failed", fmt.Sprintf("prepare worktree subdirectory: %v", err))
				}
			}
			cwd = wtDir
			req["workspaceUris"] = []string{fileURI(cwd)}
		}
	} else if projectID != "" {
		delete(req, "workspaceUris")
		req["projectEnvConfig"] = object{"projectId": projectID, "defaultProjectEnvironment": object{}}
	}
	native, e := a.short("StartCascade", req)
	if e != nil {
		return nil, e
	}
	if useWorktree && projectID != "" {
		var wtPath string
		for _, rawURI := range array(obj(native["projectEnvInfo"])["workspaceUris"]) {
			if p := localPath(str(rawURI)); p != "" {
				wtPath = p
				break
			}
		}
		resolvedCwd := filepath.Clean(cwd)
		if r, err := filepath.EvalSymlinks(resolvedCwd); err == nil {
			resolvedCwd = filepath.Clean(r)
		}
		resolvedWt := filepath.Clean(wtPath)
		if resolvedWt != "" {
			if r, err := filepath.EvalSymlinks(resolvedWt); err == nil {
				resolvedWt = filepath.Clean(r)
			}
		}
		if wtPath == "" || resolvedWt == resolvedCwd {
			return nil, protocolError("worktree_create_failed", "Hub did not create an isolated worktree for this project; ensure the project root is configured as a Git repository")
		}
		cwd = wtPath
	}
	sid := str(native["cascadeId"])
	if sid == "" {
		return nil, errors.New("Hub returned an empty cascadeId")
	}
	annotations := object{}
	if title := str(params["title"]); title != "" {
		annotations["title"] = title
	}
	if mode := str(selectionInput["accessModeId"]); mode != "" {
		annotations["permissionPreset"] = mode
	}
	if len(annotations) > 0 {
		if e = a.annotate(sid, annotations); e != nil {
			return nil, fmt.Errorf("configure new Hub conversation %s: %w", sid, e)
		}
	}
	title := str(params["title"])
	if title == "" {
		title = "Antigravity conversation"
	}
	value := object{"resource": routed(route, sid), "project": nil, "title": title, "status": "idle", "createdAt": now(), "updatedAt": now(), "workspaceRoot": cwd, "selection": selection}
	if mode := str(selection["accessModeId"]); mode != "" {
		value["permissionLevel"] = mode
	}
	if projectID != "" {
		value["project"] = routed(route, projectID)
	}
	if m := obj(selection["model"]); len(m) > 0 {
		value["model"] = m["modelId"]
	}
	c := &conversation{Route: clone(route), Value: value, Items: []object{}, Turns: []object{}, Accepted: map[string]acceptedTurn{}, Loaded: a.generation, Native: nativeConversation{ID: sid, Source: appDataDirIDE}, Activity: 1, LocalTitle: params["title"] != nil}
	p.mu.Lock()
	defer p.mu.Unlock()
	key := conversationKey(route, sid)
	if indexed := p.conversations[key]; indexed != nil {
		c.Native = indexed.Native
		c.Activity = indexed.Activity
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
	p.mu.Unlock()
	if e != nil {
		return nil, e
	}
	a, e := p.hubForConversation(c)
	if e != nil {
		return nil, e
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
		if mode := str(sel["accessModeId"]); mode != "" {
			c.Value["permissionLevel"] = mode
		} else {
			delete(c.Value, "permissionLevel")
		}
		if m := obj(sel["model"]); len(m) > 0 {
			c.Value["model"] = m["modelId"]
		} else {
			delete(c.Value, "model")
		}
		if e = p.saveLocked(); e != nil {
			return nil, e
		}
	}
	if p.client == a && !p.stopping {
		c.desktop.interested = true
		p.syncDesktopLocked(c, a, true)
	}
	return object{"selection": clone(sel)}, nil
}
