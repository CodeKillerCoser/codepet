package main

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"strings"
	"time"
)

type nativeOperation struct {
	Hash           string `json:"hash"`
	Stage          string `json:"stage"`
	ConversationID string `json:"conversationId,omitempty"`
	ProjectID      string `json:"projectId,omitempty"`
	Result         object `json:"result,omitempty"`
}

// A helper owns exactly one CLI process until EOF bootstrap completes. It
// creates native identities without a user prompt; execution stays in the ACP.
func (p *provider) bootstrap(executable, cwd, projectID string, newProject bool, opKey string) (nativeConversation, error) {
	args := []string{}
	if newProject {
		args = append(args, "--new-project")
	} else {
		args = append(args, "--project="+projectID)
	}
	args = append(args, "--input-format", "stream-json", "--output-format", "stream-json")
	cmd := exec.Command(executable, args...)
	cmd.Dir = cwd
	prepareProcess(cmd)
	cmd.Stderr = os.Stderr
	var output limitedBuffer
	cmd.Stdout = &output
	p.mu.Lock()
	if p.stopping {
		p.mu.Unlock()
		return nativeConversation{}, errors.New("Provider stopping")
	}
	if e := cmd.Start(); e != nil {
		p.mu.Unlock()
		return nativeConversation{}, e
	}
	p.helpers[cmd] = true
	p.mu.Unlock()
	done := make(chan error, 1)
	go func() { done <- cmd.Wait() }()
	var err error
	select {
	case err = <-done:
	case <-time.After(24 * time.Second):
		killProcess(cmd)
		<-done
		err = errors.New("native bootstrap timed out; creation result unknown")
	}
	p.mu.Lock()
	delete(p.helpers, cmd)
	p.mu.Unlock()
	scanner := bufio.NewScanner(bytes.NewReader(output.Bytes()))
	scanner.Buffer(make([]byte, 65536), maxRecord)
	sid := ""
	for scanner.Scan() {
		var event object
		if jsonUnmarshal(scanner.Bytes(), &event) != nil {
			continue
		}
		if event["event"] == "init" {
			sid = str(event["conversation_id"])
		}
	}
	if sid != "" {
		p.mu.Lock()
		op := p.operations[opKey]
		op.ConversationID = sid
		p.operations[opKey] = op
		saveErr := p.saveLocked()
		p.mu.Unlock()
		if saveErr != nil {
			return nativeConversation{}, saveErr
		}
	}
	if err != nil {
		return nativeConversation{}, fmt.Errorf("native bootstrap result unknown: %w", err)
	}
	if scanner.Err() != nil {
		return nativeConversation{}, scanner.Err()
	}
	if sid == "" {
		return nativeConversation{}, errors.New("native bootstrap exited without a conversation ID; do not retry creation automatically")
	}
	n, e := p.store.summary(sid)
	if e != nil {
		return nativeConversation{}, e
	}
	if n.ProjectID == "" {
		return nativeConversation{}, errors.New("native bootstrap returned no project identity")
	}
	if !newProject && n.ProjectID != projectID {
		return nativeConversation{}, errors.New("native bootstrap selected a different project")
	}
	return n, nil
}

type limitedBuffer struct{ bytes.Buffer }

func (b *limitedBuffer) Write(value []byte) (int, error) {
	if b.Len()+len(value) > maxRecord {
		return 0, errors.New("native helper output exceeds limit")
	}
	return b.Buffer.Write(value)
}
func jsonUnmarshal(value []byte, out any) error { return json.Unmarshal(value, out) }

func (p *provider) beginOperationLocked(key, hash string) (nativeOperation, error) {
	if old, ok := p.operations[key]; ok {
		if old.Hash != hash {
			return nativeOperation{}, protocolError("idempotency_conflict", "operation key already used for different input")
		}
		return old, nil
	}
	op := nativeOperation{Hash: hash, Stage: "started"}
	p.operations[key] = op
	if e := p.saveLocked(); e != nil {
		delete(p.operations, key)
		return nativeOperation{}, e
	}
	return op, nil
}
func safeProjectName(name string) bool {
	return strings.TrimSpace(name) != "" && name != "." && name != ".." && !strings.ContainsAny(name, "/\\\x00")
}
