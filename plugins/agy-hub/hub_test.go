package main

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"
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
		owned:      true,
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
	p.instances[routeKey(route)] = &instance{value: object{
		"route":        route,
		"pluginId":     pluginID,
		"instanceKind": "agy-hub",
		"displayName":  "Antigravity Hub",
		"harness":      object{"id": "agy-hub", "displayName": "Antigravity Hub"},
		"status":       "ready",
		"capabilities": p.capabilities,
	}}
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

func initTestGitRepo(t *testing.T, dir string) {
	t.Helper()
	for _, args := range [][]string{
		{"init", "-b", "main"},
		{"config", "user.email", "test@example.com"},
		{"config", "user.name", "Test"},
	} {
		cmd := exec.Command("git", args...)
		cmd.Dir = dir
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v (%s)", args, err, out)
		}
	}
	if err := os.WriteFile(filepath.Join(dir, "README.md"), []byte("hi\n"), 0600); err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{
		{"add", "."},
		{"commit", "-m", "init"},
	} {
		cmd := exec.Command("git", args...)
		cmd.Dir = dir
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v (%s)", args, err, out)
		}
	}
}

func TestWorktreeModeCapabilitiesAndCreateConversation(t *testing.T) {
	tmp := t.TempDir()
	repo := filepath.Join(tmp, "repo")
	if err := os.MkdirAll(repo, 0700); err != nil {
		t.Fatal(err)
	}
	initTestGitRepo(t, repo)
	nonGit := filepath.Join(tmp, "nongit")
	if err := os.MkdirAll(nonGit, 0700); err != nil {
		t.Fatal(err)
	}
	projectWt := filepath.Join(tmp, "worktrees", "repo", "wt-project")
	standaloneWt := filepath.Join(tmp, "worktrees", "repo", "wt-standalone")

	var lastStartReq object
	var createWtCalls int
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req object
		_ = json.NewDecoder(r.Body).Decode(&req)
		w.Header().Set("Content-Type", "application/json")
		switch r.URL.Path {
		case servicePath + "GetMendelFlags":
			_, _ = w.Write([]byte(`{"experimentConfig":{"experiments":[]}}`))
		case servicePath + "GetCascadeModelConfigData":
			_, _ = w.Write([]byte(`{"clientModelConfigs":[{"modelId":"m1","label":"M1","modelOrAlias":{"model":"m1"}}]}`))
		case servicePath + "ReadProjects":
			resp := object{
				"projects": []any{
					object{
						"id":   "proj-git",
						"name": "repo",
						"projectResources": object{
							"resources": []any{
								object{"gitFolder": object{"folderUri": fileURI(repo), "defaultBranch": "main"}},
							},
						},
					},
					object{
						"id":   "proj-nongit",
						"name": "nongit",
						"projectResources": object{
							"resources": []any{
								object{"folderUri": fileURI(nonGit)},
							},
						},
					},
				},
			}
			_ = json.NewEncoder(w).Encode(resp)
		case servicePath + "CreateWorktree":
			createWtCalls++
			_ = os.MkdirAll(standaloneWt, 0700)
			_ = json.NewEncoder(w).Encode(object{
				"worktreeDirUri": fileURI(standaloneWt),
				"worktreeName":   "wt-standalone",
			})
		case servicePath + "StartCascade":
			lastStartReq = req
			resp := object{"cascadeId": newID()}
			if cfg := obj(req["projectEnvConfig"]); len(obj(cfg["newEnvironmentArgs"])) == 0 && cfg["newEnvironmentArgs"] != nil {
				_ = os.MkdirAll(projectWt, 0700)
				resp["projectEnvInfo"] = object{
					"environmentId": "env-1",
					"workspaceUris": []any{fileURI(projectWt)},
				}
			}
			_ = json.NewEncoder(w).Encode(resp)
		default:
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	h := &hubClient{
		base:       srv.URL,
		http:       srv.Client(),
		ctx:        context.Background(),
		generation: "gen-wt",
		appDataDir: appDataDirIDE,
		models:     map[string]object{},
	}
	caps, err := h.capabilities()
	if err != nil {
		t.Fatalf("capabilities failed: %v", err)
	}
	wsMode := obj(obj(caps["conversationCreate"])["workspaceMode"])
	if wsMode["defaultId"] != "local" {
		t.Fatalf("expected default workspaceMode local, got %v", wsMode["defaultId"])
	}
	var hasWorktree bool
	for _, opt := range array(wsMode["options"]) {
		if obj(opt)["id"] == "worktree" {
			hasWorktree = true
		}
	}
	if !hasWorktree {
		t.Fatalf("expected worktree option in capabilities, got %v", wsMode)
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
	p.capabilities = caps
	route := object{"deviceId": "dev-1", "providerPluginId": pluginID, "providerInstanceId": "agy-hub"}
	p.instances[routeKey(route)] = &instance{value: object{
		"route":        route,
		"pluginId":     pluginID,
		"instanceKind": "agy-hub",
		"displayName":  "Antigravity Hub",
		"harness":      object{"id": "agy-hub", "displayName": "Antigravity Hub"},
		"status":       "ready",
		"capabilities": p.capabilities,
	}}
	p.client = h

	// 1. Project worktree mode uses native projectEnvConfig.newEnvironmentArgs and preserves project identity.
	projRef := full(route, "proj-git")
	res, err := p.createConversation(object{
		"route":         route,
		"project":       projRef,
		"workspaceMode": "worktree",
	})
	if err != nil {
		t.Fatalf("project worktree createConversation failed: %v", err)
	}
	conv := obj(res["conversation"])
	if str(conv["workspaceRoot"]) != projectWt {
		t.Fatalf("expected project worktree path %q, got %q", projectWt, str(conv["workspaceRoot"]))
	}
	if str(obj(conv["project"])["nativeResourceId"]) != "proj-git" {
		t.Fatalf("expected project proj-git preserved, got %v", conv["project"])
	}
	if obj(lastStartReq["projectEnvConfig"])["newEnvironmentArgs"] == nil {
		t.Fatalf("expected newEnvironmentArgs in StartCascade, got %v", lastStartReq)
	}

	// 2. Standalone worktree mode calls CreateWorktree and passes the worktree URI.
	res, err = p.createConversation(object{
		"route":         route,
		"workspaceRoot": repo,
		"workspaceMode": "worktree",
	})
	if err != nil {
		t.Fatalf("standalone worktree createConversation failed: %v", err)
	}
	if createWtCalls != 1 {
		t.Fatalf("expected 1 CreateWorktree call, got %d", createWtCalls)
	}
	conv = obj(res["conversation"])
	if str(conv["workspaceRoot"]) != standaloneWt {
		t.Fatalf("expected standalone worktree path %q, got %q", standaloneWt, str(conv["workspaceRoot"]))
	}

	// 3. Non-git folder rejects worktree mode explicitly.
	if _, err := p.createConversation(object{
		"route":         route,
		"workspaceRoot": nonGit,
		"workspaceMode": "worktree",
	}); err == nil {
		t.Fatal("expected worktree mode on non-git folder to fail")
	}

	// 4. Unsupported workspaceMode is rejected.
	if _, err := p.createConversation(object{
		"route":         route,
		"workspaceRoot": repo,
		"workspaceMode": "cloud-unknown",
	}); err == nil {
		t.Fatal("expected unsupported workspaceMode to fail")
	}
}

func TestHistoryFromStepsDisambiguatesDuplicateUserMessageIDs(t *testing.T) {
	sdk, err := loadContracts()
	if err != nil {
		t.Fatal(err)
	}
	p := newProvider(sdk, func(object) error { return nil }, func(e error) { t.Fatal(e) })
	r := object{"deviceId": "test", "providerPluginId": pluginID, "providerInstanceId": "agy-hub"}
	c := &conversation{
		Route: r,
		Value: object{"resource": routed(r, "sid"), "project": nil, "title": "Dup QA", "status": "idle", "updatedAt": now()},
	}
	// Duplicate clientMessageId across consecutive and non-consecutive user steps (e.g. IDE retry/steer without c.Steered entry).
	steps := []any{
		object{"type": "CORTEX_STEP_TYPE_USER_INPUT", "userInput": object{"clientMessageId": "msg-1", "items": []any{object{"text": "first"}}}},
		object{"type": "CORTEX_STEP_TYPE_USER_INPUT", "userInput": object{"clientMessageId": "msg-1", "items": []any{object{"text": "retry same id"}}}},
		object{"type": "CORTEX_STEP_TYPE_PLANNER_RESPONSE", "plannerResponse": object{"response": "ok"}},
		object{"type": "CORTEX_STEP_TYPE_USER_INPUT", "userInput": object{"clientMessageId": "msg-2", "items": []any{object{"text": "second"}}}},
		object{"type": "CORTEX_STEP_TYPE_USER_INPUT", "userInput": object{"clientMessageId": "msg-1", "items": []any{object{"text": "reused earlier id"}}}},
	}
	p.historyFromSteps(c, steps, false)
	if len(c.Items) != 5 {
		t.Fatalf("expected all 5 steps preserved with unique IDs, got %d", len(c.Items))
	}
	seenIDs := map[string]bool{}
	seenContentIDs := map[string]bool{}
	for _, item := range c.Items {
		id := str(obj(item["resource"])["nativeResourceId"])
		if seenIDs[id] {
			t.Fatalf("duplicate item id %q in %v", id, c.Items)
		}
		seenIDs[id] = true
		for _, content := range array(item["contents"]) {
			cid := str(obj(content)["contentId"])
			if seenContentIDs[cid] {
				t.Fatalf("duplicate contentId %q in %v", cid, c.Items)
			}
			seenContentIDs[cid] = true
		}
	}
	if len(c.Turns) != 2 {
		t.Fatalf("expected 2 unique turns, got %d", len(c.Turns))
	}
}

func TestDiscoverAndAttachExternalHubWithoutKillingOrHijacking(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	daemonDir := filepath.Join(home, ".gemini", "antigravity", "daemon")
	convDir := filepath.Join(home, ".gemini", "antigravity", "conversations")
	if err := os.MkdirAll(daemonDir, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(convDir, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(convDir, "active-ide.db"), []byte("db"), 0600); err != nil {
		t.Fatal(err)
	}
	const wantToken = "external-csrf-token"
	var loadTrajectoryCalls atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/healthz":
			w.WriteHeader(http.StatusOK)
		case servicePath + "ListProjects":
			if r.Header.Get("X-Codeium-Csrf-Token") != wantToken {
				http.Error(w, "forbidden", http.StatusForbidden)
				return
			}
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"projectIds":[]}`))
		case servicePath + "LoadTrajectory":
			loadTrajectoryCalls.Add(1)
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{}`))
		default:
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	var port int
	if _, err := json.Marshal(srv.URL); err == nil {
		// Parse host:port from httptest server URL.
		u := srv.Listener.Addr().String()
		_, portStr, _ := strings.Cut(u, ":")
		for i := len(u) - 1; i >= 0; i-- {
			if u[i] == ':' {
				portStr = u[i+1:]
				break
			}
		}
		for _, ch := range portStr {
			port = port*10 + int(ch-'0')
		}
	}
	// Write a stale dead-PID file and a live discovery file using our own PID.
	stale := object{"pid": 99999999, "httpPort": 1, "lsVersion": "1.0.0", "csrfToken": "dead"}
	live := object{"pid": os.Getpid(), "httpPort": port, "lsVersion": "2.39.0", "csrfToken": wantToken}
	bStale, _ := json.Marshal(stale)
	bLive, _ := json.Marshal(live)
	if err := os.WriteFile(filepath.Join(daemonDir, "hub_1.json"), bStale, 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(daemonDir, "hub_live.json"), bLive, 0600); err != nil {
		t.Fatal(err)
	}

	found := discoverExternalHub(appDataDirIDE, 0)
	if found == nil {
		t.Fatal("expected discoverExternalHub to find live external Hub")
	}
	if found.PID != os.Getpid() || found.HTTPPort != port || found.LSVersion != "2.39.0" {
		t.Fatalf("unexpected discovery: %+v", found)
	}

	var onClosedCalled atomic.Bool
	attached := attachHub(found, "", appDataDirIDE, func(*hubClient) { onClosedCalled.Store(true) })
	if attached.owned {
		t.Fatal("attached hub must not be marked owned")
	}
	// Attached external Hub must NEVER probe unseen .db files with LoadTrajectory.
	attached.syncDiskConversations()
	if loadTrajectoryCalls.Load() != 0 {
		t.Fatalf("attached hub must not call LoadTrajectory, got %d", loadTrajectoryCalls.Load())
	}
	// Closing an attached Hub must NOT terminate the external process or fire spurious onClosed.
	attached.close()
	if onClosedCalled.Load() {
		t.Fatal("intentional close of attached hub must not invoke onClosed")
	}

	// An owned Hub must also skip LoadTrajectory whenever another live Hub exists for the same appDataDir.
	owned := &hubClient{
		owned:            true,
		pid:              os.Getpid() + 1,
		appDataDir:       appDataDirIDE,
		base:             srv.URL,
		http:             srv.Client(),
		ctx:              context.Background(),
		summaryCache:     map[string]nativeConversation{},
		ignoredSummaries: map[string]bool{},
		diskProbed:       map[string]diskFileStamp{},
	}
	owned.syncDiskConversations()
	if loadTrajectoryCalls.Load() != 0 {
		t.Fatalf("owned hub must not call LoadTrajectory while an external hub is alive, got %d", loadTrajectoryCalls.Load())
	}

	// Simulate an attached external Hub disconnecting when another external Hub is discoverable:
	// onClosed should automatically recover and re-attach without sticking in error.
	sdk, err := loadContracts()
	if err != nil {
		t.Fatal(err)
	}
	p := newProvider(sdk, func(object) error { return nil }, func(e error) { t.Fatal(e) })
	p.initialized = true
	p.initParams = object{"hostDeviceId": "dev-1"}
	route := object{"deviceId": "dev-1", "providerPluginId": pluginID, "providerInstanceId": "agy-hub"}
	p.instances[routeKey(route)] = &instance{value: object{
		"route":        route,
		"pluginId":     pluginID,
		"instanceKind": "agy-hub",
		"displayName":  "Antigravity Hub",
		"harness":      object{"id": "agy-hub", "displayName": "Antigravity Hub"},
		"status":       "ready",
		"capabilities": p.capabilities,
	}}
	oldCtx, oldCancel := context.WithCancel(context.Background())
	oldCancel()
	old := &hubClient{
		owned:      false,
		pid:        99999998,
		appDataDir: appDataDirIDE,
		ctx:        oldCtx,
		stop:       oldCancel,
		exited:     make(chan struct{}),
		generation: "old-gen",
		models:     map[string]object{},
	}
	close(old.exited)
	p.client = old

	p.onClosed(old)
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		p.mu.Lock()
		recovered := p.client != nil && p.client != old && p.instances[routeKey(route)].value["status"] == "ready"
		p.mu.Unlock()
		if recovered {
			break
		}
		time.Sleep(20 * time.Millisecond)
	}
	p.mu.Lock()
	recoveredClient := p.client
	status := p.instances[routeKey(route)].value["status"]
	p.mu.Unlock()
	if recoveredClient == nil || recoveredClient == old || status != "ready" {
		t.Fatalf("expected automatic recovery to live hub, got client=%v status=%v", recoveredClient, status)
	}
	recoveredClient.close()
}
