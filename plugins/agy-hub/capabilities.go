package main

import (
	"time"
)

const presetPrefix = "AGENT_PERMISSION_PRESET_"

func inheritNativePermission(selection, cap object, preset string) {
	delete(selection, "accessModeId")
	for _, raw := range array(obj(cap["accessMode"])["options"]) {
		if obj(raw)["id"] == preset {
			selection["accessModeId"] = preset
			return
		}
	}
}

// Match the local Hub picker. Only offer a choice set when the account flags
// and sandbox information are available. Managed policies stay in Hub.
func (h *hubClient) permissions() object {
	var flags map[string]bool
	for attempt := 0; attempt < 8; attempt++ {
		r, e := h.short("GetMendelFlags", object{})
		if e != nil {
			return nil
		}
		experiments := array(obj(r["experimentConfig"])["experiments"])
		if len(experiments) > 0 {
			flags = map[string]bool{}
			for _, v := range experiments {
				x := obj(v)
				flags[str(x["keyString"])] = x["disabled"] != true
			}
			break
		}
		select {
		case <-h.ctx.Done():
			return nil
		case <-time.After(400 * time.Millisecond):
		}
	}
	if !flags["permission-v2"] || !flags["enable-conversation-scoped-permissions"] || !flags["enable-permissions-selector"] {
		return nil
	}
	admin, e := h.short("FetchAdminControls", object{})
	if e != nil || admin["adminControlsApplicable"] == true {
		return nil
	}
	config, e := h.short("GetServerConfiguration", object{})
	if e != nil {
		return nil
	}
	sandbox := obj(config["config"])["sandboxAvailable"] == true
	options := []any{}
	for _, preset := range []struct {
		id, label string
		available bool
	}{
		{"REQUEST_REVIEW", "Request Review", true}, {"DEFAULT", "Default", sandbox}, {"AUTO", "Auto", sandbox && flags["enable-auto-permission-preset"]}, {"TURBO", "Turbo", true},
	} {
		if preset.available {
			options = append(options, object{"id": presetPrefix + preset.id, "displayName": preset.label})
		}
	}
	return object{"options": options}
}

func (h *hubClient) capabilities() (object, error) {
	selection := object{}
	if perm := h.permissions(); perm != nil {
		selection["accessMode"] = perm
	}
	r, e := h.short("GetCascadeModelConfigData", object{})
	if e != nil {
		return nil, e
	}
	def := obj(obj(r["defaultOverrideModelConfig"])["modelOrAlias"])
	models := []any{}
	nextModels := map[string]object{}
	defaultID := ""
	for _, raw := range array(r["clientModelConfigs"]) {
		v := obj(raw)
		id := str(v["modelId"])
		m := obj(v["modelOrAlias"])
		if id == "" || len(m) == 0 || v["disabled"] == true {
			continue
		}
		label := str(v["label"])
		if label == "" {
			label = id
		}
		nextModels[id] = m
		models = append(models, object{"id": id, "displayName": label})
		if digest(m) == digest(def) {
			defaultID = id
		}
	}
	h.modelsMu.Lock()
	h.models = nextModels
	h.modelsMu.Unlock()
	if len(models) > 0 {
		catalog := object{"kind": "flat", "models": models}
		if defaultID != "" {
			catalog["defaultSelection"] = object{"kind": "flat", "modelId": defaultID}
		}
		selection["modelCatalog"] = catalog
	}
	cap := object{"methods": []any{"project.list", "project.get", "project.create", "conversation.create", "conversation.get", "conversation.list", "conversation.search", "conversation.active.list", "conversation.unread.list", "conversation.markRead", "conversation.releaseInteraction", "turn.start", "turn.interrupt", "turn.steer", "approval.resolve"}, "extensions": []any{}, "turnSend": selection, "conversationCreate": object{"supportsTitle": true, "selection": selection, "workspaceMode": object{"options": []any{object{"id": "local", "displayName": "Local folder"}, object{"id": "worktree", "displayName": "Worktree"}}, "defaultId": "local"}}, "conversationListQuery": object{"updatedAfter": true, "ids": true, "orderedIds": true}}
	cap["revision"] = "agy-hub-" + digest(cap)[:20]
	return cap, nil
}

func capabilitiesIncomplete(cap object) bool {
	turnSend := obj(cap["turnSend"])
	return len(obj(turnSend["modelCatalog"])) == 0 || len(obj(turnSend["accessMode"])) == 0
}
