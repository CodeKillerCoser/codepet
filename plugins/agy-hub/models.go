package main

type nativeConversation struct {
	ID, ProjectID, Title, Preview, Cwd, Source, Status, Stamp string
	Preset                                                    string
	UpdatedAt                                                 int64
	Steps                                                     int64
	Active                                                    bool
}

type nativeOperation struct {
	Hash           string `json:"hash"`
	Stage          string `json:"stage"`
	ConversationID string `json:"conversationId,omitempty"`
	ProjectID      string `json:"projectId,omitempty"`
	Result         object `json:"result,omitempty"`
}
