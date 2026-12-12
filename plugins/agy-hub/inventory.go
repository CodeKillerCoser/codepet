package main

import (
	"fmt"
	"os"
	"strings"
	"time"
)

func (p *provider) refreshNative(route object, force bool) error {
	p.refreshMu.Lock()
	defer p.refreshMu.Unlock()
	p.mu.Lock()
	_, e := p.instanceLocked(route)
	last := p.refreshTimes[routeKey(route)]
	stopping := p.stopping
	p.mu.Unlock()
	if e != nil {
		return e
	}
	if stopping {
		return protocolError("not_ready", "Provider stopping")
	}
	a, e := p.readyHub(route)
	if e != nil {
		return e
	}
	if !force && time.Since(last) < 500*time.Millisecond {
		return nil
	}
	summaries, e := a.summaries()
	if e != nil {
		return e
	}
	a.summaryMu.Lock()
	known := make(map[string]bool, len(summaries)+len(a.ignoredSummaries))
	for _, n := range summaries {
		known[n.ID] = true
	}
	for id := range a.ignoredSummaries {
		known[id] = true
	}
	a.summaryMu.Unlock()
	p.mu.Lock()
	cliRunning := p.cliClient != nil && p.cliClient.ctx.Err() == nil
	p.mu.Unlock()
	var cli *hubClient
	if cliRunning || hasUnseenCLIDiskDBs(known) {
		if cHub, cliErr := p.ensureCLIHub(route); cliErr == nil && cHub != nil {
			cli = cHub
			if cliRows, err := cli.summaries(); err == nil && len(cliRows) > 0 {
				byID := make(map[string]nativeConversation, len(summaries)+len(cliRows))
				for _, n := range summaries {
					byID[n.ID] = n
				}
				for _, n := range cliRows {
					if conversationSourceOnDisk(n.ID) != appDataDirCLI {
						continue
					}
					n.Source = appDataDirCLI
					prev, exists := byID[n.ID]
					if !exists || n.UpdatedAt > prev.UpdatedAt || (prev.Title == "" && n.Title != "") || n.Steps > prev.Steps {
						byID[n.ID] = n
					}
				}
				summaries = make([]nativeConversation, 0, len(byID))
				for _, n := range byID {
					summaries = append(summaries, n)
				}
			}
		}
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.stopping || p.client != a {
		return protocolError("not_ready", "Provider stopping")
	}
	hasConvRoot := appDataConversationsDir(appDataDirIDE) != ""
	changed := false
	seen := map[string]bool{}
	for _, n := range summaries {
		key := conversationKey(route, n.ID)
		c := p.conversations[key]
		diskSrc := conversationSourceOnDisk(n.ID)
		if diskSrc != "" {
			n.Source = diskSrc
		} else if hasConvRoot && (c == nil || (c.active == nil && c.Loaded != a.generation && (cli == nil || c.Loaded != cli.generation))) {
			continue
		}
		seen[n.ID] = true
		advanced := c != nil && n.Steps != c.Native.Steps

		if c == nil {
			title := n.Title
			if strings.TrimSpace(title) == "" {
				title = "Antigravity conversation"
			}
			value := object{"resource": routed(route, n.ID), "project": nil, "title": title, "preview": n.Preview, "status": n.Status, "updatedAt": n.UpdatedAt}
			if n.ProjectID != "" {
				value["project"] = routed(route, n.ProjectID)
			}
			if n.Cwd != "" {
				value["workspaceRoot"] = n.Cwd
			}
			selection, err := normalizeSelection(obj(p.capabilities["turnSend"]), object{}, object{})
			if err == nil {
				inheritNativePermission(selection, obj(p.capabilities["turnSend"]), n.Preset)
				value["selection"] = selection
				if x := selection["accessModeId"]; x != nil {
					value["permissionLevel"] = x
				}
				if x := obj(selection["model"])["modelId"]; x != nil {
					value["model"] = x
				}
			}
			c = &conversation{Route: clone(route), Value: value, Items: []object{}, Turns: []object{}, Accepted: map[string]acceptedTurn{}, Native: n, Activity: 1}
			p.conversations[key] = c
			changed = true
			if !last.IsZero() {
				p.publishActivityLocked(c)
				p.emit("event.conversationUpserted", object{"conversation": c.Value})
			}
		} else if c.Native.Stamp != n.Stamp || c.Native.Source != n.Source {
			old := c.Native
			c.Native = n
			if c.active == nil {
				sel := obj(c.Value["selection"])
				inheritNativePermission(sel, obj(p.capabilities["turnSend"]), n.Preset)
				c.Value["selection"] = sel
				if n.Preset != "" {
					c.Value["permissionLevel"] = n.Preset
				} else {
					delete(c.Value, "permissionLevel")
				}
			}
			changed = true
			if !c.LocalTitle && n.Title != "" {
				c.Value["title"] = n.Title
			}
			c.Value["preview"] = n.Preview
			if c.active == nil {
				c.Value["status"] = n.Status
			}
			if n.UpdatedAt > number(c.Value["updatedAt"]) {
				c.Value["updatedAt"] = n.UpdatedAt
			}
			if n.ProjectID != "" {
				c.Value["project"] = routed(route, n.ProjectID)
			}
			if old.Stamp != "" {
				p.bumpActivityLocked(c)
			}
			p.emit("event.conversationUpserted", object{"conversation": c.Value})
		}
		p.syncDesktopLocked(c, a, advanced)
	}
	for key, c := range p.conversations {
		if routeKey(c.Route) == routeKey(route) && c.Native.Stamp != "" && !seen[c.Native.ID] && c.active == nil {
			c.desktop.release()
			delete(p.conversations, key)
			changed = true
			p.emit("event.conversationDeleted", object{"conversation": full(c.Route, c.Native.ID)})
		}
	}
	p.refreshTimes[routeKey(route)] = time.Now()
	if changed {
		return p.saveLocked()
	}
	return nil
}

// maybeHandOffToExternalHub switches from an owned spawned `agy --hub` to an
// external Hub (such as Antigravity.app's language_server) as soon as one
// appears and no owned turn is active, preventing split-brain access to the
// shared ~/.gemini/antigravity database.
func (p *provider) maybeHandOffToExternalHub() {
	p.mu.Lock()
	old := p.client
	if p.stopping || old == nil || !old.owned {
		p.mu.Unlock()
		return
	}
	for _, c := range p.conversations {
		if c.active != nil && c.active.client == old {
			p.mu.Unlock()
			return
		}
	}
	oldPID := old.pid
	executable := old.executable
	p.mu.Unlock()

	ext := discoverExternalHub(appDataDirIDE, oldPID)
	if ext == nil {
		return
	}
	next := attachHub(ext, executable, appDataDirIDE, p.onClosed)
	caps, capErr := next.capabilities()
	if capErr != nil {
		next.setModels(old.cloneModels())
	}

	p.lifecycle.Lock()
	p.mu.Lock()
	if p.stopping || p.client != old {
		p.mu.Unlock()
		p.lifecycle.Unlock()
		next.close()
		return
	}
	for _, c := range p.conversations {
		if c.active != nil && c.active.client == old {
			p.mu.Unlock()
			p.lifecycle.Unlock()
			next.close()
			return
		}
	}
	p.client = next
	for _, c := range p.conversations {
		if c.desktop.hub == old {
			c.desktop.stop()
		}
		if c.Loaded == old.generation {
			c.Loaded = ""
		}
	}
	if capErr == nil && caps != nil {
		p.capabilities = caps
	}
	for _, i := range p.instances {
		if i.value["status"] == "ready" {
			i.value["harness"] = object{"id": "agy-hub", "displayName": "Antigravity Hub", "version": next.version}
			if capErr == nil && caps != nil {
				i.value["capabilities"] = caps
			}
			p.emit("event.instanceStatusChanged", object{"instance": i.value})
		}
	}
	cli := p.cliClient
	models := next.cloneModels()
	p.mu.Unlock()
	p.lifecycle.Unlock()

	if cli != nil && len(models) > 0 {
		cli.setModels(models)
	}
	old.close()
}

func (p *provider) startInventoryPoll() {
	p.mu.Lock()
	if p.pollStarted {
		p.mu.Unlock()
		return
	}
	p.pollStarted = true
	p.mu.Unlock()
	go func() {
		ticker := time.NewTicker(2 * time.Second)
		defer ticker.Stop()
		lastError := ""
		var lastCapCheck time.Time
		var lastHandoffCheck time.Time
		for {
			select {
			case <-p.stopPoll:
				return
			case <-ticker.C:
				if time.Since(lastHandoffCheck) >= 4*time.Second {
					lastHandoffCheck = time.Now()
					p.maybeHandOffToExternalHub()
				}
				p.mu.Lock()
				routes := []object{}
				for _, i := range p.instances {
					if i.value["status"] == "ready" {
						routes = append(routes, clone(obj(i.value["route"])))
					}
				}
				var refreshClient *hubClient
				if len(routes) > 0 && p.client != nil && capabilitiesIncomplete(p.capabilities) && time.Since(lastCapCheck) >= 15*time.Second {
					refreshClient = p.client
					lastCapCheck = time.Now()
				}
				p.mu.Unlock()
				if refreshClient != nil {
					if caps, err := refreshClient.capabilities(); err == nil {
						models := refreshClient.cloneModels()
						p.mu.Lock()
						cli := p.cliClient
						if !p.stopping && p.client == refreshClient && caps["revision"] != p.capabilities["revision"] {
							p.capabilities = caps
							for _, i := range p.instances {
								if i.value["status"] == "ready" {
									i.value["capabilities"] = caps
									p.emit("event.instanceStatusChanged", object{"instance": i.value})
								}
							}
						}
						p.mu.Unlock()
						if cli != nil {
							cli.setModels(models)
						}
					}
				}
				for _, route := range routes {
					if e := p.refreshNative(route, true); e != nil {
						if e.Error() != lastError {
							fmt.Fprintln(os.Stderr, "agy inventory:", e)
							lastError = e.Error()
						}
					} else {
						lastError = ""
					}
				}
			}
		}
	}()
}
