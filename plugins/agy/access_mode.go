package main

// This policy only handles permission requests delivered to the ACP client.
// The native session keeps its execution mode, sandbox and permission rules.
const autoApproveMode = "auto-approve"

func permissionChoices() object {
	return object{"defaultId": "default", "options": []any{
		object{"id": "default", "displayName": "按原生规则审批", "description": "AGY 请求审批时，由你决定是否允许。"},
		object{"id": autoApproveMode, "displayName": "自动批准工具请求", "description": "仅为当前对话自动选择 AGY 提供的单次允许；沿用原生沙箱和文件访问范围。"},
	}}
}

// Previous versions stored ACP execution modes in the access selection.
// Retain the explicit adapter opt-in and map every other old value to review.
func migrateAccessSelection(selection object, fallback string) string {
	id := str(selection["accessModeId"])
	if id == "" {
		id = fallback
	}
	if id == "full-access" || id == autoApproveMode {
		id = autoApproveMode
	} else {
		id = "default"
	}
	if selection != nil {
		selection["accessModeId"] = id
	}
	return id
}
