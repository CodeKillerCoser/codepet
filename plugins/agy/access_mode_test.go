package main

import (
	"strings"
	"testing"
)

func TestAutoApproveIsExplicitAndIsolatedBetweenSessions(t *testing.T) {
	h := newHarness(t, t.TempDir())
	first, second := h.create(t), h.create(t)
	access := obj(obj(h.p.capabilities["turnSend"])["accessMode"])
	if access["defaultId"] != "default" {
		t.Fatal("new option changed the native default")
	}
	found := false
	for _, entry := range array(access["options"]) {
		if obj(entry)["id"] == autoApproveMode {
			found = obj(entry)["displayName"] == "自动批准工具请求"
		}
	}
	if !found || len(array(access["options"])) != 2 {
		t.Fatal("missing usable full access entry")
	}
	shared := h.p.client
	full := h.turnParams(first, "full", "approval")
	full["selection"] = object{"accessModeId": autoApproveMode}
	h.call(t, "turn.start", full)
	h.call(t, "turn.start", h.turnParams(second, "normal", "approval"))
	h.wait(t, first, "idle")
	h.wait(t, second, "waiting-approval")
	if !strings.Contains(h.text(t, first), "permission:allow-once") {
		t.Fatal("full access did not grant the one-time native choice")
	}
	if h.p.client != shared {
		t.Fatal("permission selection replaced the shared ACP")
	}
	h.p.mu.Lock()
	defer h.p.mu.Unlock()
	for _, approval := range h.p.approvals {
		if obj(approval.conv.Value["resource"])["nativeResourceId"] == first["nativeResourceId"] {
			t.Fatal("full access emitted an unnecessary approval card")
		}
	}
}

func TestAutoApproveCanReturnToDefaultAndSurvivesReadback(t *testing.T) {
	h := newHarness(t, t.TempDir())
	c := h.create(t)
	params := h.turnParams(c, "full", "approval")
	params["selection"] = object{"accessModeId": autoApproveMode}
	h.call(t, "turn.start", params)
	h.wait(t, c, "idle")
	view := h.call(t, "conversation.get", object{"conversation": c})
	if obj(view["conversation"])["permissionLevel"] != autoApproveMode {
		t.Fatal("history reset the explicit full access selection")
	}
	params = h.turnParams(c, "normal", "approval")
	params["selection"] = object{"accessModeId": "default"}
	h.call(t, "turn.start", params)
	h.wait(t, c, "waiting-approval")
}

func TestLegacyPermissionSelections(t *testing.T) {
	for old, want := range map[string]string{"plan": "default", "auto": "default", "accept-edits": "default", "full-access": autoApproveMode, autoApproveMode: autoApproveMode} {
		selection := object{"accessModeId": old}
		if migrateAccessSelection(selection, "") != want || selection["accessModeId"] != want {
			t.Fatal(old, selection)
		}
	}
}
