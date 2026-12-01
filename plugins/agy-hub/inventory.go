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
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.stopping || p.client != a {
		return protocolError("not_ready", "Provider stopping")
	}
	changed := false
	seen := map[string]bool{}
	for _, n := range summaries {
		seen[n.ID] = true
		key := conversationKey(route, n.ID)
		c := p.conversations[key]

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
		} else if c.Native.Stamp != n.Stamp {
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
	}
	for key, c := range p.conversations {
		if routeKey(c.Route) == routeKey(route) && c.Native.Stamp != "" && !seen[c.Native.ID] && c.active == nil {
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
		for {
			select {
			case <-p.stopPoll:
				return
			case <-ticker.C:
				p.mu.Lock()
				routes := []object{}
				for _, i := range p.instances {
					if i.value["status"] == "ready" {
						routes = append(routes, clone(obj(i.value["route"])))
					}
				}
				p.mu.Unlock()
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
