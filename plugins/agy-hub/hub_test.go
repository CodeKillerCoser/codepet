package main

import (
	"encoding/json"
	"os"
	"path/filepath"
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
