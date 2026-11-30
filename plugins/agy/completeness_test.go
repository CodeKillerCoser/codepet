package main

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func writeNativeFixture(root string, n nativeConversation) error {
	path := filepath.Join(root, "antigravity-cli", "conversation_summaries.db")
	if e := os.MkdirAll(filepath.Dir(path), 0700); e != nil {
		return e
	}
	db, e := sql.Open("sqlite", path)
	if e != nil {
		return e
	}
	defer db.Close()
	_, e = db.Exec(`CREATE TABLE IF NOT EXISTS conversation_summaries(conversation_id TEXT PRIMARY KEY,project_id TEXT,title TEXT,preview TEXT,workspace_uris TEXT,last_modified_time TEXT,status TEXT,not_fully_idle INTEGER,step_count INTEGER,nesting_depth INTEGER,parent_conversation_id TEXT)`)
	if e != nil {
		return e
	}
	uris, _ := json.Marshal([]string{(&url.URL{Scheme: "file", Path: filepath.ToSlash(n.Cwd)}).String()})
	state := "CASCADE_RUN_STATUS_IDLE"
	busy := 0
	if n.Active {
		state = "CASCADE_RUN_STATUS_RUNNING"
		busy = 1
	}
	_, e = db.Exec(`INSERT OR REPLACE INTO conversation_summaries VALUES(?,?,?,?,?,?,?,?,?,0,'')`, n.ID, n.ProjectID, n.Title, n.Preview, string(uris), time.UnixMilli(n.UpdatedAt).UTC().Format(time.RFC3339Nano), state, busy, n.Steps)
	return e
}
func fixtureBootstrap() {
	if os.Getenv("AGY_FIXTURE_HELPER_HANG") == "1" {
		time.Sleep(time.Hour)
	}
	root := os.Getenv("AGY_FIXTURE_NATIVE_ROOT")
	if root == "" {
		os.Exit(4)
	}
	cwd, _ := os.Getwd()
	project := ""
	newProject := false
	for _, arg := range os.Args[1:] {
		if arg == "--new-project" {
			newProject = true
		}
		if strings.HasPrefix(arg, "--project=") {
			project = strings.TrimPrefix(arg, "--project=")
		}
	}
	if newProject {
		project = newID()
		directory := filepath.Join(root, "config", "projects")
		_ = os.MkdirAll(directory, 0700)
		raw := object{"id": project, "name": filepath.Base(cwd), "projectResources": object{"resources": []any{object{"folderUri": (&url.URL{Scheme: "file", Path: filepath.ToSlash(cwd)}).String()}}}, "settings": object{"preserved": true}}
		if atomicJSON(filepath.Join(directory, project+".json"), raw) != nil {
			os.Exit(5)
		}
	}
	sid := newID()
	if writeNativeFixture(root, nativeConversation{ID: sid, ProjectID: project, Title: "", Cwd: cwd, UpdatedAt: now()}) != nil {
		os.Exit(6)
	}
	if path := os.Getenv("AGY_FIXTURE_HELPER_LAUNCHES"); path != "" {
		f, _ := os.OpenFile(path, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0600)
		fmt.Fprintln(f, os.Getpid())
		f.Close()
	}
	b, _ := json.Marshal(object{"event": "init", "conversation_id": sid})
	fmt.Println(string(b))
}
func TestNativeProjectsCreateListGetAndConversationBinding(t *testing.T) {
	h := newHarness(t, t.TempDir())
	t.Setenv("AGY_FIXTURE_NATIVE_ROOT", h.p.store.root)
	launches := filepath.Join(t.TempDir(), "launches")
	t.Setenv("AGY_FIXTURE_HELPER_LAUNCHES", launches)
	root := t.TempDir()
	params := object{"route": h.route, "idempotencyKey": "create-one", "name": "Native project", "roots": []any{object{"path": root}}, "metadata": object{"test": "yes"}}
	created := h.call(t, "project.create", params)
	native := str(obj(obj(created["project"])["resource"])["nativeResourceId"])
	if native == "" {
		t.Fatal("no native project ID")
	}
	same := h.call(t, "project.create", params)
	if obj(obj(same["project"])["resource"])["nativeResourceId"] != native {
		t.Fatal("duplicate native project")
	}
	conflict := clone(params)
	conflict["name"] = "different"
	if _, e := h.p.handle("project.create", conflict); e == nil {
		t.Fatal("idempotency conflict accepted")
	}
	list := h.call(t, "project.list", object{"route": h.route})
	if len(array(list["projects"])) != 1 {
		t.Fatal(list)
	}
	project := full(h.route, native)
	got := h.call(t, "project.get", object{"project": project})
	if obj(got["project"])["name"] != "Native project" {
		t.Fatal(got)
	}
	raw, _ := fileObject(filepath.Join(h.p.store.root, "config", "projects", native+".json"))
	if obj(raw["settings"])["preserved"] != true {
		t.Fatal("rename lost native settings")
	}
	conv := h.call(t, "conversation.create", object{"route": h.route, "project": project, "permissionLevel": "default"})
	value := obj(conv["conversation"])
	if obj(value["project"])["nativeResourceId"] != native {
		t.Fatal(value)
	}
	sid := str(obj(value["resource"])["nativeResourceId"])
	source, e := h.p.store.summary(sid)
	if e != nil || source.ProjectID != native {
		t.Fatal(source, e)
	}
	if _, e = h.p.handle("conversation.create", object{"route": h.route, "project": project, "permissionLevel": "default", "workspaceRoot": t.TempDir()}); e == nil {
		t.Fatal("mismatched project root accepted")
	}
	b, _ := os.ReadFile(launches)
	if len(strings.Fields(string(b))) != 2 {
		t.Fatalf("expected project bootstrap + conversation bootstrap, got %s", b)
	}
}
func TestRecentQueriesSnapshotsAndReaderProgress(t *testing.T) {
	h := newHarness(t, t.TempDir())
	a, b := h.create(t), h.create(t)
	h.p.mu.Lock()
	ca, _ := h.p.conversationLocked(a)
	cb, _ := h.p.conversationLocked(b)
	ca.Value["updatedAt"] = int64(100)
	cb.Value["updatedAt"] = int64(200)
	h.p.mu.Unlock()
	params := object{"route": h.route, "projectFilter": object{"kind": "all"}, "query": object{"kind": "updatedAfter", "updatedAfter": 100}, "readerScope": "phone", "limit": 1}
	first := h.call(t, "conversation.list", params)
	if len(array(first["conversations"])) != 1 {
		t.Fatal(first)
	}
	cursor := str(obj(first["pageInfo"])["nextCursor"])
	if cursor == "" {
		t.Fatal(first)
	}
	h.p.mu.Lock()
	ca.Value["updatedAt"] = int64(300)
	h.p.bumpActivityLocked(ca)
	seen := activityVersion(ca)
	h.p.mu.Unlock()
	secondParams := clone(params)
	secondParams["cursor"] = cursor
	second := h.call(t, "conversation.list", secondParams)
	if number(obj(array(second["conversations"])[0])["updatedAt"]) != 100 {
		t.Fatal("snapshot mutated after first page", second)
	}
	changed := clone(secondParams)
	changed["readerScope"] = "other"
	if _, e := h.p.handle("conversation.list", changed); e == nil {
		t.Fatal("cursor changed reader")
	}
	ids := object{"route": h.route, "projectFilter": object{"kind": "all"}, "query": object{"kind": "ids", "ids": []any{a["nativeResourceId"], b["nativeResourceId"]}, "orderByUpdatedAt": true}}
	ordered := h.call(t, "conversation.list", ids)
	if obj(obj(array(ordered["conversations"])[0])["resource"])["nativeResourceId"] != a["nativeResourceId"] {
		t.Fatal(ordered)
	}
	unread := h.call(t, "conversation.unread.list", object{"route": h.route, "readerScope": "phone"})
	if len(array(unread["conversations"])) != 1 {
		t.Fatal(unread)
	}
	h.p.mu.Lock()
	h.p.bumpActivityLocked(ca)
	h.p.mu.Unlock()
	older := h.call(t, "conversation.markRead", object{"conversation": a, "readerScope": "phone", "observedActivityVersion": seen})
	if obj(older["readState"])["unread"] != true {
		t.Fatal("old observation marked newer activity read")
	}
	h.p.mu.Lock()
	current := activityVersion(ca)
	h.p.mu.Unlock()
	read := h.call(t, "conversation.markRead", object{"conversation": a, "readerScope": "phone", "observedActivityVersion": current})
	if obj(read["readState"])["unread"] != false {
		t.Fatal(read)
	}
	if _, e := h.p.handle("conversation.markRead", object{"conversation": b, "readerScope": "phone", "observedActivityVersion": current}); e == nil {
		t.Fatal("cross-conversation version accepted")
	}
}
func TestColdNativeConversationListLoadAndContinue(t *testing.T) {
	h := newHarness(t, t.TempDir())
	id := "external-native-1"
	cwd := t.TempDir()
	if e := writeNativeFixture(h.p.store.root, nativeConversation{ID: id, Title: "Native existing conversation", Preview: "historical", Cwd: cwd, Steps: 2, UpdatedAt: now()}); e != nil {
		t.Fatal(e)
	}
	list := h.call(t, "conversation.list", object{"route": h.route, "projectFilter": object{"kind": "all"}, "query": object{"kind": "updatedAfter", "updatedAfter": 0}, "readerScope": "mobile"})
	if len(array(list["conversations"])) != 1 {
		t.Fatal(list)
	}
	resource := full(h.route, id)
	history := h.call(t, "conversation.get", object{"conversation": resource})
	if len(array(history["items"])) != 2 {
		t.Fatal("native replay missing", history)
	}
	h.call(t, "conversation.acquireInteraction", object{"conversation": resource})
	h.call(t, "turn.start", h.turnParams(resource, "continue-native", "continued"))
	h.wait(t, resource, "idle")
	if !strings.Contains(h.text(t, resource), "historical answer") || !strings.Contains(h.text(t, resource), "continued") {
		t.Fatal("native continuation lost history")
	}
}

func TestNativeIOFailureDoesNotMasqueradeAsMissingOrDelete(t *testing.T) {
	h := newHarness(t, t.TempDir())
	root := h.p.store.root
	if e := writeNativeFixture(root, nativeConversation{ID: "exists", Title: "Exists", Cwd: t.TempDir(), Steps: 1, UpdatedAt: now()}); e != nil {
		t.Fatal(e)
	}
	if e := h.p.refreshNative(h.route, true); e != nil {
		t.Fatal(e)
	}
	path := filepath.Join(root, "antigravity-cli", "conversation_summaries.db")
	if e := os.WriteFile(path, []byte("not a SQLite database"), 0600); e != nil {
		t.Fatal(e)
	}
	if e := h.p.refreshNative(h.route, true); e == nil {
		t.Fatal("corrupt native source treated as empty")
	}
	h.p.mu.Lock()
	c, e := h.p.conversationLocked(full(h.route, "exists"))
	h.p.mu.Unlock()
	if e != nil || c == nil {
		t.Fatal("IO failure deleted known conversation")
	}
}
func TestActiveSnapshotIsCompleteAndImmutable(t *testing.T) {
	h := newHarness(t, t.TempDir())
	refs := []object{h.create(t), h.create(t), h.create(t)}
	h.p.mu.Lock()
	for _, ref := range refs {
		c, _ := h.p.conversationLocked(ref)
		c.Value["status"] = "running"
	}
	h.p.mu.Unlock()
	params := object{"route": h.route, "limit": 1}
	first := h.call(t, "conversation.active.list", params)
	revision := first["revision"]
	h.p.mu.Lock()
	for _, ref := range refs {
		c, _ := h.p.conversationLocked(ref)
		c.Value["status"] = "idle"
	}
	h.p.mu.Unlock()
	count := len(array(first["conversations"]))
	cursor := str(obj(first["pageInfo"])["nextCursor"])
	for cursor != "" {
		next := h.call(t, "conversation.active.list", object{"route": h.route, "limit": 1, "cursor": cursor})
		if next["revision"] != revision {
			t.Fatal("revision changed within immutable snapshot")
		}
		count += len(array(next["conversations"]))
		cursor = str(obj(next["pageInfo"])["nextCursor"])
	}
	if count != 3 {
		t.Fatalf("active snapshot truncated: %d", count)
	}
	fresh := h.call(t, "conversation.active.list", object{"route": h.route})
	if len(array(fresh["conversations"])) != 0 {
		t.Fatal(fresh)
	}
}

func TestNativeBootstrapIsReapedWhenProviderShutsDown(t *testing.T) {
	h := newHarness(t, t.TempDir())
	t.Setenv("AGY_FIXTURE_NATIVE_ROOT", h.p.store.root)
	t.Setenv("AGY_FIXTURE_HELPER_HANG", "1")
	completed := make(chan error, 1)
	go func() {
		_, e := h.p.handle("project.create", object{"route": h.route, "idempotencyKey": "shutdown-helper", "name": "Stop helper", "roots": []any{object{"path": t.TempDir()}}, "metadata": object{}})
		completed <- e
	}()
	deadline := time.Now().Add(3 * time.Second)
	started := false
	for time.Now().Before(deadline) {
		h.p.mu.Lock()
		started = len(h.p.helpers) > 0
		h.p.mu.Unlock()
		if started {
			break
		}
		time.Sleep(5 * time.Millisecond)
	}
	if !started {
		t.Fatal("native helper was not started")
	}
	h.p.shutdown()
	select {
	case e := <-completed:
		if e == nil {
			t.Fatal("stopped bootstrap returned success")
		}
	case <-time.After(3 * time.Second):
		t.Fatal("bootstrap cleanup blocked Provider shutdown")
	}
	h.p.mu.Lock()
	defer h.p.mu.Unlock()
	if len(h.p.helpers) != 0 {
		t.Fatal("native helper leaked")
	}
}
