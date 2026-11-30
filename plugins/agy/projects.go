package main

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

// This provider advertises only local-folder execution. A native virtual
// project cannot be offered as a selectable local project with empty roots.
func (p *provider) localProjects() ([]object, error) {
	projects, err := p.store.projects()
	if err != nil {
		return nil, err
	}
	available := []object{}
	for _, v := range projects {
		if len(array(v["roots"])) == 0 {
			fmt.Fprintf(os.Stderr, "agy project %s is unavailable for local execution: no local root\n", str(v["nativeId"]))
			continue
		}
		v["position"] = len(available)
		available = append(available, v)
	}
	return available, nil
}

func (p *provider) localProject(id string) (object, error) {
	v, err := p.store.project(id)
	if err != nil {
		return nil, err
	}
	if len(array(v["roots"])) == 0 {
		return nil, protocolError("unsupported", "native project has no local root; this Provider supports local-folder projects")
	}
	projects, err := p.localProjects()
	if err != nil {
		return nil, err
	}
	for _, candidate := range projects {
		if candidate["nativeId"] == id {
			return candidate, nil
		}
	}
	return nil, protocolError("not_found", "native local project changed while reading")
}

func (p *provider) projectValue(route, native object) object {
	v := clone(native)
	id := str(v["nativeId"])
	delete(v, "nativeId")
	v["resource"] = routed(route, id)
	p.mu.Lock()
	extra := clone(p.projectMetadata[id])
	p.mu.Unlock()
	if extra != nil {
		v["metadata"] = extra
	}
	return v
}
func (p *provider) projectRequest(method string, params object) (object, error) {
	route := obj(params["route"])
	if method == "project.get" {
		route = obj(params["project"])
	}
	p.mu.Lock()
	i, e := p.instanceLocked(route)
	p.mu.Unlock()
	if e != nil {
		return nil, e
	}
	switch method {
	case "project.list":
		projects, e := p.localProjects()
		if e != nil {
			return nil, e
		}
		values := []object{}
		for _, v := range projects {
			values = append(values, p.projectValue(route, v))
		}
		p.mu.Lock()
		defer p.mu.Unlock()
		rows, page, _, e := p.snapshotPageLocked(params, "projects/"+p.routeBindingLocked(route), values)
		if e != nil {
			return nil, e
		}
		return object{"projects": rows, "pageInfo": page}, nil
	case "project.get":
		v, e := p.localProject(str(route["nativeResourceId"]))
		if e != nil {
			return nil, e
		}
		return object{"project": p.projectValue(route, v)}, nil
	case "project.create":
		p.projectMu.Lock()
		defer p.projectMu.Unlock()
		name := strings.TrimSpace(str(params["name"]))
		if !safeProjectName(name) {
			return nil, invalid("project name must be nonempty and cannot contain path separators")
		}
		roots := array(params["roots"])
		if len(roots) > 1 {
			return nil, protocolError("unsupported", "native project creation currently supports one local root")
		}
		cwd := ""
		if len(roots) == 1 {
			cwd = str(obj(roots[0])["path"])
		} else {
			home, _ := os.UserHomeDir()
			cwd = filepath.Join(home, ".codepet", "remote_workspace", "agy", name)
		}
		if !filepath.IsAbs(cwd) {
			return nil, invalid("project root must be absolute")
		}
		key := routeKey(route) + "/project/" + str(params["idempotencyKey"])
		hash := digest(params)
		p.mu.Lock()
		if i.value["status"] != "ready" || p.client == nil {
			p.mu.Unlock()
			return nil, protocolError("not_ready", "agy is not ready")
		}
		executable := p.client.cmd.Path
		op, err := p.beginOperationLocked(key, hash)
		p.mu.Unlock()
		if err != nil {
			return nil, err
		}
		if op.Result != nil {
			// Preserve the creation identity, but refresh the public projection.
			// Persisted older DTOs can contain obsolete timestamps/root mappings.
			id := op.ProjectID
			if id == "" {
				id = str(obj(obj(op.Result["project"])["resource"])["nativeResourceId"])
			}
			v, err := p.localProject(id)
			if err != nil {
				return nil, err
			}
			return object{"project": p.projectValue(route, v)}, nil
		}
		var n nativeConversation
		if op.ConversationID != "" {
			n, e = p.store.summary(op.ConversationID)
			if e != nil {
				return nil, e
			}
		} else {
			if op.Stage != "started" {
				return nil, protocolError("result_unknown", "previous native creation result is unknown")
			}
			// Mark launch durably; a retry cannot blindly run --new-project again.
			p.mu.Lock()
			op.Stage = "launched"
			p.operations[key] = op
			e = p.saveLocked()
			p.mu.Unlock()
			if e != nil {
				return nil, e
			}
			if e = os.MkdirAll(cwd, 0755); e != nil {
				return nil, e
			}
			n, e = p.bootstrap(executable, cwd, "", true, key)
			if e != nil {
				return nil, e
			}
		}
		if n.ProjectID == "" {
			return nil, errors.New("new native project ID is missing")
		}
		if e = p.store.renameNewProject(n.ProjectID, name); e != nil {
			return nil, e
		}
		v, e := p.localProject(n.ProjectID)
		if e != nil {
			return nil, e
		}
		p.mu.Lock()
		p.projectMetadata[n.ProjectID] = clone(obj(params["metadata"]))
		p.mu.Unlock()
		result := object{"project": p.projectValue(route, v)}
		p.mu.Lock()
		op = p.operations[key]
		op.Stage = "complete"
		op.ProjectID = n.ProjectID
		op.Result = clone(result)
		p.operations[key] = op
		e = p.saveLocked()
		if e == nil {
			p.emit("event.projectChanged", object{"project": full(route, n.ProjectID), "changeType": "created"})
		}
		p.mu.Unlock()
		return result, e
	}
	return nil, protocolError("unsupported", "project operation not implemented")
}
