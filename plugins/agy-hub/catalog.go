package main

import (
	"context"
	"errors"
	"fmt"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"time"
)

func millis(v any) int64 {
	t, e := time.Parse(time.RFC3339Nano, str(v))
	if e != nil {
		return 0
	}
	return t.UnixMilli()
}
func fileURI(path string) string {
	return (&url.URL{Scheme: "file", Path: filepath.ToSlash(path)}).String()
}
func localPath(uri string) string {
	u, e := url.Parse(uri)
	if e != nil || u.Scheme != "file" || (u.Host != "" && u.Host != "localhost") {
		return ""
	}
	p := filepath.FromSlash(u.Path)
	if !filepath.IsAbs(p) {
		return ""
	}
	return filepath.Clean(p)
}
func summary(id string, raw object) nativeConversation {
	ann, meta := obj(raw["annotations"]), obj(raw["trajectoryMetadata"])
	n := nativeConversation{ID: id, Title: str(ann["title"]), ProjectID: str(meta["projectId"]), Preview: str(raw["summary"]), Steps: number(raw["stepCount"]), UpdatedAt: millis(raw["lastModifiedTime"]), Preset: str(ann["permissionPreset"]), Status: "idle", Stamp: digest(raw)}
	if n.Title == "" {
		n.Title = n.Preview
	}
	if n.ProjectID == "outside-of-project" {
		n.ProjectID = ""
	}
	if n.UpdatedAt == 0 {
		n.UpdatedAt = millis(raw["createdTime"])
	}
	for _, workspace := range array(raw["workspaces"]) {
		w := obj(workspace)
		n.Cwd = localPath(str(w["workspaceFolderAbsoluteUri"]))
		if n.Cwd != "" {
			break
		}
	}
	switch raw["status"] {
	case "CASCADE_RUN_STATUS_RUNNING", "CASCADE_RUN_STATUS_BUSY", "CASCADE_RUN_STATUS_CANCELING":
		n.Active = true
	}
	n.Active = n.Active || raw["notFullyIdle"] == true
	if n.Active {
		n.Status = "running"
	}
	return n
}
func (h *hubClient) watchSummaries() {
	announced := false
	for h.ctx.Err() == nil {
		first := true
		err := h.subscribe(h.ctx, "JetboxSubscribeToSummaries", object{"backend": "BACKEND_TYPE_LOCAL"}, func(msg object) {
			h.summaryMu.Lock()
			defer h.summaryMu.Unlock()
			if first {
				h.summaryCache = map[string]nativeConversation{}
				h.ignoredSummaries = map[string]bool{}
				first = false
			}
			for id, v := range obj(msg["updates"]) {
				row := obj(v)
				if obj(row["annotations"])["archived"] == true || row["trajectoryType"] == "CORTEX_TRAJECTORY_TYPE_SIDE_QUESTION" {
					delete(h.summaryCache, id)
					h.ignoredSummaries[id] = true
					continue
				}
				delete(h.ignoredSummaries, id)
				h.summaryCache[id] = summary(id, row)
			}
			for _, id := range array(msg["deletes"]) {
				sid := str(id)
				delete(h.summaryCache, sid)
				delete(h.ignoredSummaries, sid)
			}
			h.summaryErr = nil
			if !announced {
				close(h.summaryReady)
				announced = true
			}
		})
		h.summaryMu.Lock()
		if err == nil {
			err = errors.New("summary stream ended")
		}
		h.summaryErr = err
		if !announced {
			close(h.summaryReady)
			announced = true
		}
		h.summaryMu.Unlock()
		select {
		case <-h.ctx.Done():
			return
		case <-time.After(time.Second):
		}
	}
}
func appDataConversationsDir(appDataDir string) string {
	home, err := os.UserHomeDir()
	if err != nil || home == "" {
		return ""
	}
	if appDataDir == "" {
		appDataDir = appDataDirIDE
	}
	return filepath.Join(home, ".gemini", appDataDir, "conversations")
}

func conversationSourceOnDisk(id string) string {
	if hasLocalConversationFile(appDataConversationsDir(appDataDirIDE), id) {
		return appDataDirIDE
	}
	if hasLocalConversationFile(appDataConversationsDir(appDataDirCLI), id) {
		return appDataDirCLI
	}
	return ""
}

func hasUnseenCLIDiskDBs(known map[string]bool) bool {
	dir := appDataConversationsDir(appDataDirCLI)
	if dir == "" {
		return false
	}
	entries, err := os.ReadDir(dir)
	if err != nil {
		return false
	}
	for _, entry := range entries {
		if entry.IsDir() {
			continue
		}
		name := entry.Name()
		if !strings.HasSuffix(name, ".db") || strings.HasPrefix(name, ".") {
			continue
		}
		id := strings.TrimSuffix(name, ".db")
		if id != "" && filepath.Base(id) == id && !known[id] {
			return true
		}
	}
	return false
}

func hasLocalConversationFile(dir, id string) bool {
	if dir == "" || id == "" || filepath.Base(id) != id {
		return false
	}
	for _, ext := range []string{".db", ".pb"} {
		if st, err := os.Stat(filepath.Join(dir, id+ext)); err == nil && !st.IsDir() {
			return true
		}
	}
	return false
}

func conversationDiskStamp(dir, id string, info os.FileInfo) diskFileStamp {
	stamp := diskFileStamp{mod: info.ModTime().UnixNano(), size: info.Size()}
	if wal, err := os.Stat(filepath.Join(dir, id+".db-wal")); err == nil && !wal.IsDir() {
		stamp.walMod = wal.ModTime().UnixNano()
		stamp.walSize = wal.Size()
	}
	return stamp
}

// Probing unseen local .db files via LoadTrajectory is only safe for an owned
// Hub when no external Hub (such as Antigravity.app's language_server) is
// running against the same appDataDir. Calling LoadTrajectory on a live IDE
// conversation from a second Hub causes split-brain turn hijacking.
func (h *hubClient) syncDiskConversations() {
	if !h.owned {
		return
	}
	if discoverExternalHub(h.appDataDir, h.pid) != nil {
		return
	}
	dir := appDataConversationsDir(h.appDataDir)
	if dir == "" {
		return
	}
	entries, err := os.ReadDir(dir)
	if err != nil {
		return
	}
	h.summaryMu.Lock()
	if h.summaryErr != nil {
		h.summaryMu.Unlock()
		return
	}
	known := make(map[string]bool, len(h.summaryCache)+len(h.ignoredSummaries))
	for id := range h.summaryCache {
		known[id] = true
	}
	for id := range h.ignoredSummaries {
		known[id] = true
	}
	h.summaryMu.Unlock()

	now := time.Now()
	h.diskProbeMu.Lock()
	var missing []string
	for _, entry := range entries {
		if entry.IsDir() {
			continue
		}
		name := entry.Name()
		if !strings.HasSuffix(name, ".db") || strings.HasPrefix(name, ".") {
			continue
		}
		id := strings.TrimSuffix(name, ".db")
		if id == "" || filepath.Base(id) != id || known[id] {
			continue
		}
		info, err := entry.Info()
		if err != nil {
			continue
		}
		stamp := conversationDiskStamp(dir, id, info)
		// Never probe a database with a recently written WAL file (active turn).
		if stamp.walSize > 0 && now.Sub(time.Unix(0, stamp.walMod)) < 10*time.Second {
			continue
		}
		if prev, ok := h.diskProbed[id]; ok && prev == stamp {
			continue
		}
		h.diskProbed[id] = stamp
		missing = append(missing, id)
	}
	h.diskProbeMu.Unlock()
	if len(missing) == 0 {
		return
	}

	budget, cancelBudget := context.WithTimeout(h.ctx, 5*time.Second)
	defer cancelBudget()
	var loaded []string
	for _, id := range missing {
		if budget.Err() != nil {
			h.diskProbeMu.Lock()
			delete(h.diskProbed, id)
			h.diskProbeMu.Unlock()
			continue
		}
		callCtx, cancelCall := context.WithTimeout(budget, 3*time.Second)
		_, err := h.call(callCtx, "LoadTrajectory", object{"cascadeId": id})
		cancelCall()
		if err == nil {
			loaded = append(loaded, id)
		}
	}
	if len(loaded) == 0 {
		return
	}
	waitUntil := time.Now().Add(1200 * time.Millisecond)
	for time.Now().Before(waitUntil) {
		allSeen := true
		h.summaryMu.Lock()
		for _, id := range loaded {
			if _, ok := h.summaryCache[id]; !ok && !h.ignoredSummaries[id] {
				allSeen = false
				break
			}
		}
		h.summaryMu.Unlock()
		if allSeen {
			return
		}
		select {
		case <-h.ctx.Done():
			return
		case <-time.After(25 * time.Millisecond):
		}
	}
}

func (h *hubClient) summaries() ([]nativeConversation, error) {
	select {
	case <-h.ctx.Done():
		return nil, h.ctx.Err()
	case <-time.After(8 * time.Second):
		return nil, errors.New("Hub summary snapshot timed out")
	case <-h.summaryReady:
	}
	h.syncDiskConversations()
	h.summaryMu.Lock()
	defer h.summaryMu.Unlock()
	if h.summaryErr != nil {
		return nil, h.summaryErr
	}
	rows := make([]nativeConversation, 0, len(h.summaryCache))
	for _, n := range h.summaryCache {
		rows = append(rows, n)
	}
	return rows, nil
}
func parseNativeProject(v object) (object, bool, error) {
	id, name := str(v["id"]), str(v["name"])
	if id == "" || name == "" || filepath.Base(id) != id {
		return nil, false, errors.New("invalid native project identity")
	}
	if v["archived"] == true {
		return nil, false, nil
	}
	roots := []any{}
	for _, item := range array(obj(v["projectResources"])["resources"]) {
		x := obj(item)
		uri := str(x["folderUri"])
		if uri == "" {
			uri = str(obj(x["gitFolder"])["folderUri"])
		}
		if path := localPath(uri); path != "" {
			roots = append(roots, object{"path": path})
		}
	}
	if len(roots) == 0 {
		return nil, false, nil
	}
	updated := millis(v["updatedAt"])
	var created int64
	home, _ := os.UserHomeDir()
	if st, err := os.Stat(filepath.Join(home, ".gemini", "config", "projects", id+".json")); err == nil {
		created = fileCreatedAt(st)
		if updated == 0 {
			updated = st.ModTime().UnixMilli()
		}
	}
	return object{"nativeId": id, "name": name, "roots": roots, "createdAt": created, "updatedAt": updated, "position": 0, "metadata": object{}}, true, nil
}
func (h *hubClient) projects() ([]object, error) {
	res, e := h.short("ListProjects", object{"backend": "BACKEND_TYPE_LOCAL"})
	if e != nil {
		return nil, e
	}
	ids := array(res["projectIds"])
	rows := []object{}
	for start := 0; start < len(ids); start += 64 {
		r, e := h.short("ReadProjects", object{"ids": ids[start:min(start+64, len(ids))]})
		if e != nil {
			return nil, e
		}
		if len(array(r["failedIds"])) > 0 {
			return nil, errors.New("Hub could not read one or more listed projects")
		}
		for _, raw := range array(r["projects"]) {
			row, ok, err := parseNativeProject(obj(raw))
			if err != nil {
				return nil, err
			}
			if ok {
				rows = append(rows, row)
			}
		}
	}
	sort.Slice(rows, func(i, j int) bool {
		a, b := str(rows[i]["name"]), str(rows[j]["name"])
		if a == b {
			return str(rows[i]["nativeId"]) < str(rows[j]["nativeId"])
		}
		return a < b
	})
	for index, v := range rows {
		v["position"] = index
	}
	return rows, nil
}
func (h *hubClient) project(id string) (object, error) {
	if id == "" || filepath.Base(id) != id {
		return nil, protocolError("not_found", "unknown local Hub project")
	}
	r, e := h.short("ReadProjects", object{"ids": []string{id}})
	if e != nil {
		return nil, e
	}
	if len(array(r["failedIds"])) > 0 {
		return nil, protocolError("not_found", "unknown local Hub project")
	}
	for _, raw := range array(r["projects"]) {
		row, ok, err := parseNativeProject(obj(raw))
		if err != nil {
			return nil, err
		}
		if ok && row["nativeId"] == id {
			return row, nil
		}
	}
	return nil, protocolError("not_found", "unknown local Hub project")
}
func (p *provider) projectValue(route, n object) object {
	v := clone(n)
	id := str(v["nativeId"])
	delete(v, "nativeId")
	v["resource"] = routed(route, id)
	p.mu.Lock()
	defer p.mu.Unlock()
	if extra := p.projectMetadata[id]; extra != nil {
		v["metadata"] = clone(extra)
	}
	return v
}
func (p *provider) projectRequest(method string, params object) (object, error) {
	route := obj(params["route"])
	if method == "project.get" {
		route = obj(params["project"])
	}
	h, e := p.readyHub(route)
	if e != nil {
		return nil, e
	}
	switch method {
	case "project.get":
		v, e := h.project(str(route["nativeResourceId"]))
		if e != nil {
			return nil, e
		}
		return object{"project": p.projectValue(route, v)}, nil
	case "project.create":
		return p.createProject(h, route, params)
	}
	projects, e := h.projects()
	if e != nil {
		return nil, e
	}
	rows := make([]object, 0, len(projects))
	for _, v := range projects {
		rows = append(rows, p.projectValue(route, v))
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	page, info, _, e := p.snapshotPageLocked(params, "projects/"+p.routeBindingLocked(route), rows)
	return object{"projects": page, "pageInfo": info}, e
}
func gitRepositoryRoot(dir string) (string, error) {
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	out, err := exec.CommandContext(ctx, "git", "-C", dir, "rev-parse", "--show-toplevel").CombinedOutput()
	if err != nil {
		msg := strings.TrimSpace(string(out))
		if msg == "" {
			msg = err.Error()
		}
		return "", protocolError("workspace_not_git_repository", msg)
	}
	root := strings.TrimSpace(string(out))
	if root == "" {
		return "", protocolError("workspace_not_git_repository", "workspace is not a Git repository")
	}
	if resolved, err := filepath.EvalSymlinks(root); err == nil {
		root = resolved
	}
	return filepath.Clean(root), nil
}

func gitDefaultBranch(dir string) string {
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if out, err := exec.CommandContext(ctx, "git", "-C", dir, "symbolic-ref", "--short", "HEAD").Output(); err == nil {
		if branch := strings.TrimSpace(string(out)); branch != "" {
			return branch
		}
	}
	return "main"
}

func projectResourceEntry(path string) object {
	if _, err := gitRepositoryRoot(path); err == nil {
		return object{"gitFolder": object{"folderUri": fileURI(path), "defaultBranch": gitDefaultBranch(path)}}
	}
	return object{"folderUri": fileURI(path)}
}

func (p *provider) createProject(h *hubClient, route, args object) (object, error) {
	p.projectMu.Lock()
	defer p.projectMu.Unlock()
	name := strings.TrimSpace(str(args["name"]))
	if name == "" || name == "." || name == ".." || strings.ContainsAny(name, "/\\\x00") {
		return nil, invalid("invalid local project name")
	}
	roots := array(args["roots"])
	if len(roots) == 0 {
		home, _ := os.UserHomeDir()
		roots = []any{object{"path": filepath.Join(home, ".codepet", "remote_workspace", "agy-hub", name)}}
	}
	resources := []any{}
	for _, root := range roots {
		path := str(obj(root)["path"])
		if !filepath.IsAbs(path) {
			return nil, invalid("project root must be absolute")
		}
		resources = append(resources, projectResourceEntry(path))
	}
	key := routeKey(route) + "/project/" + str(args["idempotencyKey"])
	p.mu.Lock()
	op, exists := p.operations[key]
	if exists && op.Hash != digest(args) {
		p.mu.Unlock()
		return nil, invalid("project idempotency key reused for another request")
	}
	if !exists {
		op = nativeOperation{Hash: digest(args), ProjectID: newID()}
		p.operations[key] = op
		if e := p.saveLocked(); e != nil {
			delete(p.operations, key)
			p.mu.Unlock()
			return nil, e
		}
	}
	p.mu.Unlock()
	found, e := h.short("ReadProjects", object{"ids": []string{op.ProjectID}})
	if e != nil {
		return nil, e
	}
	if len(array(found["failedIds"])) > 0 {
		return nil, errors.New("failed to verify native project receipt")
	}
	if len(array(found["projects"])) == 0 {
		for _, root := range roots {
			if e := os.MkdirAll(str(obj(root)["path"]), 0700); e != nil {
				return nil, e
			}
		}
		if _, e = h.short("CreateProject", object{"backend": "BACKEND_TYPE_LOCAL", "project": object{"id": op.ProjectID, "name": name, "projectResources": object{"resources": resources}}}); e != nil {
			return nil, e
		}
	}
	row, e := h.project(op.ProjectID)
	if e != nil {
		return nil, fmt.Errorf("read created project: %w", e)
	}
	p.mu.Lock()
	p.projectMetadata[op.ProjectID] = obj(args["metadata"])
	e = p.saveLocked()
	p.mu.Unlock()
	if e != nil {
		return nil, e
	}
	val := p.projectValue(route, row)
	if !exists {
		p.emit("event.projectChanged", object{"project": full(route, op.ProjectID), "changeType": "created", "revision": newID()})
	}
	return object{"project": val}, nil
}
