package main

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"sync/atomic"
	"testing"
)

func TestPluginIdentityAndNativeInputs(t *testing.T) {
	sdk, err := loadContracts()
	if err != nil {
		t.Fatal(err)
	}
	b, err := os.ReadFile("codepet-provider.json")
	if err != nil {
		t.Fatal(err)
	}
	var manifest object
	if err := json.Unmarshal(b, &manifest); err != nil {
		t.Fatal(err)
	}
	if err := validate(sdk.manifest, manifest); err != nil {
		t.Fatal(err)
	}
	if manifest["pluginId"] != pluginID || obj(array(manifest["instances"])[0])["instanceKind"] != "agy-hub" {
		t.Fatal("Hub identity does not match handshake")
	}
	cap := object{"accessMode": object{"options": []any{object{"id": presetPrefix + "TURBO"}}}}
	selection, err := normalizeSelection(cap, object{"accessModeId": presetPrefix + "TURBO"}, nil)
	if err != nil {
		t.Fatal(err)
	}
	inheritNativePermission(selection, cap, "")
	if selection["accessModeId"] != nil {
		t.Fatal("inherited permission escalated")
	}
	if _, err := normalizeSelection(cap, object{"accessModeId": "plan"}, nil); err == nil {
		t.Fatal("accepted a non-permission mode")
	}
	if approvalAnswer("elicitation", nil, nil, true) != nil {
		t.Fatal("unexpected approval for user input")
	}
	if answer := approvalAnswer("permission", nil, nil, false); answer["allow"] != false || answer["scope"] != "PERMISSION_SCOPE_ONCE" {
		t.Fatal(answer)
	}
}

func TestHistoryAndApprovalEventsMatchSDK(t *testing.T) {
	sdk, err := loadContracts()
	if err != nil {
		t.Fatal(err)
	}
	p := newProvider(sdk, func(object) error { return nil }, func(e error) { t.Fatal(e) })
	r := object{"deviceId": "test", "providerPluginId": pluginID, "providerInstanceId": "agy-hub"}
	c := &conversation{Route: r, Value: object{"resource": routed(r, "sid"), "project": nil, "title": "QA", "status": "running", "updatedAt": now()}, Steered: map[string]string{"steer": "turn1"}}
	turn := object{"resource": routed(r, "turn1"), "conversation": c.Value["resource"], "status": "running"}
	c.active = &activeTurn{value: turn}
	steps := []any{
		object{"type": "CORTEX_STEP_TYPE_USER_INPUT", "userInput": object{"clientMessageId": "turn1", "items": []any{object{"text": "first"}}}},
		object{"type": "CORTEX_STEP_TYPE_USER_INPUT", "userInput": object{"clientMessageId": "steer", "items": []any{object{"text": "second"}}}},
		object{"type": "CORTEX_STEP_TYPE_RUN_COMMAND", "status": "CORTEX_STEP_STATUS_WAITING", "runCommand": object{"commandLine": "pwd"}, "requestedInteraction": object{"runCommand": object{}}},
		object{"type": "CORTEX_STEP_TYPE_PLANNER_RESPONSE", "plannerResponse": object{"response": "hello"}},
		object{"type": "CORTEX_STEP_TYPE_ERROR_MESSAGE", "errorMessage": object{"error": object{"shortError": "model disconnected"}}},
	}
	p.historyFromSteps(c, steps, true)
	if len(c.Turns) != 1 || len(c.Items) != len(steps) {
		t.Fatalf("turns %d, items %d", len(c.Turns), len(c.Items))
	}
	p.observeApprovalsLocked(c, c.active, "trajectory", steps)
	if c.Value["status"] != "waiting-approval" || len(p.approvals) != 1 {
		t.Fatal(c.Value)
	}
	p.observeApprovalsLocked(c, c.active, "trajectory", nil)
	if c.Value["status"] != "running" {
		t.Fatal(c.Value)
	}
}

func TestMobileAllocatesWorkspaceOnFirstUse(t *testing.T) {
	tmp := t.TempDir()
	root := filepath.Join(tmp, "agy-hub")
	cwd := filepath.Join(root, "task", "new-id")
	for i := 0; i < 2; i++ {
		if err := ensureWorkspace(cwd, root); err != nil {
			t.Fatal(err)
		}
	}
	if st, err := os.Stat(cwd); err != nil || !st.IsDir() {
		t.Fatal("missing mobile workspace")
	}
	if err := ensureWorkspace(filepath.Join(tmp, "elsewhere", "missing"), root); !os.IsNotExist(err) {
		t.Fatalf("unexpected error %v", err)
	}
}

func TestNormalizeSelectionDegradesStalePreviousButRejectsExplicitInput(t *testing.T) {
	stale := object{
		"accessModeId": presetPrefix + "TURBO",
		"model":        object{"kind": "flat", "modelId": "retired-model"},
	}
	// Empty capabilities (e.g. cold start before OAuth completes) must not block acquire.
	sel, err := normalizeSelection(object{}, object{}, stale)
	if err != nil {
		t.Fatalf("stale selection with empty capabilities failed: %v", err)
	}
	if len(sel) != 0 {
		t.Fatalf("expected stale selection to clear when capabilities are empty, got %v", sel)
	}
	// Explicit input against empty capabilities must still fail.
	if _, err := normalizeSelection(object{}, object{"accessModeId": presetPrefix + "TURBO"}, object{}); err == nil {
		t.Fatal("expected explicit permission against empty capabilities to fail")
	}
	if _, err := normalizeSelection(object{}, object{"model": object{"kind": "flat", "modelId": "x"}}, object{}); err == nil {
		t.Fatal("expected explicit model against empty capabilities to fail")
	}
	// Retired persisted model falls back to defaultSelection; explicit unknown model still fails.
	cap := object{
		"accessMode": object{"options": []any{object{"id": presetPrefix + "REQUEST_REVIEW"}}},
		"modelCatalog": object{
			"kind":             "flat",
			"models":           []any{object{"id": "current-model", "displayName": "Current"}},
			"defaultSelection": object{"kind": "flat", "modelId": "current-model"},
		},
	}
	sel, err = normalizeSelection(cap, object{}, stale)
	if err != nil {
		t.Fatalf("stale selection fallback failed: %v", err)
	}
	if sel["accessModeId"] != nil {
		t.Fatalf("expected unsupported persisted accessModeId to be cleared, got %v", sel["accessModeId"])
	}
	if obj(sel["model"])["modelId"] != "current-model" {
		t.Fatalf("expected retired persisted model to fall back to default, got %v", sel["model"])
	}
	if _, err := normalizeSelection(cap, object{"model": object{"kind": "flat", "modelId": "retired-model"}}, object{}); err == nil {
		t.Fatal("expected explicit unsupported model to fail")
	}
}

func TestSingleProjectReadBypassesListProjects(t *testing.T) {
	var listCalls atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case servicePath + "ListProjects":
			listCalls.Add(1)
			http.Error(w, "should not list", http.StatusInternalServerError)
		case servicePath + "ReadProjects":
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(object{
				"projects": []any{object{
					"id":   "proj-1",
					"name": "Demo",
					"projectResources": object{
						"resources": []any{object{"folderUri": fileURI("/tmp/demo")}},
					},
				}},
			})
		default:
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()
	h := &hubClient{base: srv.URL, http: srv.Client(), ctx: context.Background()}
	proj, err := h.project("proj-1")
	if err != nil {
		t.Fatalf("project read failed: %v", err)
	}
	if listCalls.Load() != 0 {
		t.Fatalf("expected 0 ListProjects calls, got %d", listCalls.Load())
	}
	if proj["nativeId"] != "proj-1" || proj["name"] != "Demo" || proj["position"] != 0 {
		t.Fatalf("unexpected project: %v", proj)
	}
}

func TestSyncDiskConversationsAndDualStoreRouting(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	ideDir := filepath.Join(home, ".gemini", "antigravity", "conversations")
	cliDir := filepath.Join(home, ".gemini", "antigravity-cli", "conversations")
	if err := os.MkdirAll(ideDir, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(cliDir, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(ideDir, "ide-new.db"), []byte("db"), 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(cliDir, "cli-chat.db"), []byte("db"), 0600); err != nil {
		t.Fatal(err)
	}
	var ideLoads atomic.Int32
	var h *hubClient
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != servicePath+"LoadTrajectory" {
			http.NotFound(w, r)
			return
		}
		var req object
		_ = json.NewDecoder(r.Body).Decode(&req)
		if req["cascadeId"] == "ide-new" {
			ideLoads.Add(1)
			h.summaryMu.Lock()
			h.summaryCache["ide-new"] = nativeConversation{ID: "ide-new", Title: "IDE Chat", Status: "idle", Stamp: "s1"}
			h.summaryMu.Unlock()
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte("{}"))
	}))
	defer srv.Close()
	ready := make(chan struct{})
	close(ready)
	h = &hubClient{
		base:       srv.URL,
		http:       srv.Client(),
		ctx:        context.Background(),
		generation: "gen-ide",
		appDataDir: appDataDirIDE,
		summaryCache: map[string]nativeConversation{
			"cli-chat":      {ID: "cli-chat", Title: "CLI Chat", Status: "idle", Stamp: "s0"},
			"deleted-ghost": {ID: "deleted-ghost", Title: "Deleted", Status: "idle", Stamp: "s2"},
		},
		ignoredSummaries: map[string]bool{},
		summaryReady:     ready,
		diskProbed:       map[string]diskFileStamp{},
	}
	cliReady := make(chan struct{})
	close(cliReady)
	cliHub := &hubClient{
		base:             srv.URL,
		http:             srv.Client(),
		ctx:              context.Background(),
		generation:       "gen-cli",
		appDataDir:       appDataDirCLI,
		summaryCache:     map[string]nativeConversation{"cli-chat": {ID: "cli-chat", Title: "CLI Chat", Status: "idle", Stamp: "s0"}},
		ignoredSummaries: map[string]bool{},
		summaryReady:     cliReady,
		diskProbed:       map[string]diskFileStamp{},
	}
	sdk, err := loadContracts()
	if err != nil {
		t.Fatal(err)
	}
	p := newProvider(sdk, func(object) error { return nil }, func(e error) { t.Fatal(e) })
	dataDir := t.TempDir()
	p.dataDir = dataDir
	p.stateFile = filepath.Join(dataDir, "state.json")
	p.initialized = true
	p.initParams = object{"hostDeviceId": "dev-1"}
	route := object{"deviceId": "dev-1", "providerPluginId": pluginID, "providerInstanceId": "agy-hub"}
	p.instances[routeKey(route)] = &instance{value: object{"route": route, "status": "ready"}}
	p.client = h
	p.cliClient = cliHub
	// Seed a truly deleted conversation with no .db in either store.
	p.conversations[conversationKey(route, "deleted-ghost")] = &conversation{
		Route:  route,
		Value:  object{"resource": routed(route, "deleted-ghost"), "title": "Deleted", "status": "idle"},
		Native: nativeConversation{ID: "deleted-ghost", Stamp: "s2"},
	}

	if err := p.refreshNative(route, true); err != nil {
		t.Fatalf("refreshNative failed: %v", err)
	}
	if ideLoads.Load() != 1 {
		t.Fatalf("expected 1 LoadTrajectory call for new IDE db, got %d", ideLoads.Load())
	}
	ideConv := p.conversations[conversationKey(route, "ide-new")]
	cliConv := p.conversations[conversationKey(route, "cli-chat")]
	if ideConv == nil || ideConv.Native.Source != appDataDirIDE {
		t.Fatalf("expected IDE conversation with source %q, got %+v", appDataDirIDE, ideConv)
	}
	if cliConv == nil || cliConv.Native.Source != appDataDirCLI {
		t.Fatalf("expected CLI conversation with source %q, got %+v", appDataDirCLI, cliConv)
	}
	if p.conversations[conversationKey(route, "deleted-ghost")] != nil {
		t.Fatal("expected deleted conversation missing from both stores to be pruned")
	}
	if got, err := p.hubForConversation(ideConv); err != nil || got != h {
		t.Fatalf("expected IDE conversation to route to primary hub, got %v err=%v", got, err)
	}
	if got, err := p.hubForConversation(cliConv); err != nil || got != cliHub {
		t.Fatalf("expected CLI conversation to route to CLI hub, got %v err=%v", got, err)
	}
	// Second refresh must not re-probe ide-new since it is now in summaryCache.
	if err := p.refreshNative(route, true); err != nil {
		t.Fatalf("second refreshNative failed: %v", err)
	}
	if ideLoads.Load() != 1 {
		t.Fatalf("expected no duplicate LoadTrajectory call, got %d", ideLoads.Load())
	}
}
