package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"
	"time"
)

// The subprocess fixture speaks ACP; the Provider under test owns and reaps it.
// It never impersonates a successful cloud validation.
func TestMain(m *testing.M) {
	for _, arg := range os.Args[1:] {
		if arg == "--input-format" {
			fixtureBootstrap()
			os.Exit(0)
		}
	}
	if len(os.Args) == 2 && os.Args[1] == "provider-helper" {
		if run() != nil {
			os.Exit(1)
		}
		os.Exit(0)
	}
	if len(os.Args) == 2 && os.Args[1] == "acp" {
		fixtureACP()
		os.Exit(0)
	}
	os.Exit(m.Run())
}
func fixtureACP() {
	var mu sync.Mutex
	send := func(v any) { mu.Lock(); defer mu.Unlock(); b, _ := json.Marshal(v); fmt.Println(string(b)) }
	var sessions atomic.Int64
	waits := sync.Map{}
	permissions := sync.Map{}
	if file := os.Getenv("AGY_FIXTURE_LAUNCHES"); file != "" {
		f, _ := os.OpenFile(file, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0600)
		fmt.Fprintln(f, os.Getpid())
		f.Close()
	}
	config := func(sid string) object {
		return object{"sessionId": sid, "modes": object{"currentModeId": "default", "availableModes": []any{object{"id": "default", "name": "Default"}, object{"id": "plan", "name": "Plan"}}}, "models": object{"currentModelId": "fixture-fast", "availableModels": []any{object{"modelId": "fixture-fast", "name": "Fixture fast"}, object{"modelId": "fixture-other", "name": "Fixture other"}}}}
	}
	update := func(sid string, u object) {
		send(object{"jsonrpc": "2.0", "method": "session/update", "params": object{"sessionId": sid, "update": u}})
	}
	scanner := bufio.NewScanner(os.Stdin)
	for scanner.Scan() {
		var m rpcMessage
		_ = json.Unmarshal(scanner.Bytes(), &m)
		reply := func(result object) { send(object{"jsonrpc": "2.0", "id": m.ID, "result": result}) }
		if m.Method == "" {
			if ch, ok := permissions.Load(string(m.ID)); ok {
				var result object
				_ = json.Unmarshal(m.Result, &result)
				ch.(chan object) <- result
			}
			continue
		}
		sid := str(m.Params["sessionId"])
		switch m.Method {
		case "initialize":
			reply(object{"protocolVersion": 1, "agentInfo": object{"name": "ACP fixture", "version": "1.5.18"}, "agentCapabilities": object{"sessionCapabilities": object{"resume": object{}, "close": object{}}}})
		case "session/new":
			reply(config(fmt.Sprintf("fixture-%d-%d", os.Getpid(), sessions.Add(1))))
		case "session/load":
			update(sid, object{"sessionUpdate": "user_message_chunk", "content": object{"type": "text", "text": "historical question"}})
			update(sid, object{"sessionUpdate": "agent_message_chunk", "content": object{"type": "text", "text": "historical answer"}})
			reply(config(sid))
		case "session/resume":
			reply(config(sid))
		case "session/set_mode":
			send(object{"jsonrpc": "2.0", "id": m.ID, "error": object{"code": -32601, "message": "permission selection must preserve the native mode"}})
		case "session/close", "session/set_model":
			reply(object{})
		case "session/cancel":
			if ch, ok := waits.Load(sid); ok {
				select {
				case ch.(chan struct{}) <- struct{}{}:
				default:
				}
			}
		case "session/prompt":
			text := str(obj(array(m.Params["prompt"])[0])["text"])
			cancel := make(chan struct{}, 1)
			waits.Store(sid, cancel)
			go func(m rpcMessage, sid, text string, cancel chan struct{}) {
				defer waits.Delete(sid)
				result := func(reason string) {
					send(object{"jsonrpc": "2.0", "id": m.ID, "result": object{"stopReason": reason}})
				}
				if text == "crash" {
					os.Exit(7)
				}
				if text == "wait" {
					<-cancel
					result("cancelled")
					return
				}
				if text == "approval" {
					update(sid, object{"sessionUpdate": "tool_call", "toolCallId": "tool-1", "title": "Read proof", "kind": "read", "status": "pending", "rawInput": object{"path": "proof.txt"}})
					permissionID := json.RawMessage(`"permission-` + sid + `"`)
					ch := make(chan object, 1)
					permissions.Store(string(permissionID), ch)
					defer permissions.Delete(string(permissionID))
					send(object{"jsonrpc": "2.0", "id": permissionID, "method": "session/request_permission", "params": object{"sessionId": sid, "toolCall": object{"toolCallId": "tool-1", "title": "Read proof", "kind": "read"}, "options": []any{object{"optionId": "allow-always", "kind": "allow_always", "name": "Always allow"}, object{"optionId": "allow-once", "kind": "allow_once", "name": "Allow once"}, object{"optionId": "deny-once", "kind": "reject_once", "name": "Deny"}}}})
					select {
					case response := <-ch:
						text = "permission:" + str(obj(response["outcome"])["optionId"])
					case <-cancel:
						result("cancelled")
						return
					}
					update(sid, object{"sessionUpdate": "tool_call_update", "toolCallId": "tool-1", "status": "completed", "rawOutput": object{"proof": "OK"}})
				}
				update(sid, object{"sessionUpdate": "agent_thought_chunk", "content": object{"type": "text", "text": "Thinking"}})
				update(sid, object{"sessionUpdate": "agent_message_chunk", "content": object{"type": "text", "text": "pid:" + fmt.Sprint(os.Getpid()) + " "}})
				update(sid, object{"sessionUpdate": "agent_message_chunk", "content": object{"type": "text", "text": text}})
				result("end_turn")
			}(m, sid, text, cancel)
		default:
			send(object{"jsonrpc": "2.0", "id": m.ID, "error": object{"code": -32601, "message": "unknown fixture method"}})
		}
	}
}

type harness struct {
	p       *provider
	schemas *contracts
	route   object
	events  chan object
	errors  chan error
	params  object
}

func newHarness(t *testing.T, dir string) *harness {
	t.Helper()
	schemas, e := loadContracts()
	if e != nil {
		t.Fatal(e)
	}
	h := &harness{schemas: schemas, events: make(chan object, 4096), errors: make(chan error, 16), route: object{"deviceId": "test-device", "providerPluginId": pluginID, "providerInstanceId": "agy-test"}}
	h.p = newProvider(schemas, func(event object) error { h.events <- event; return nil }, func(e error) { h.errors <- e })
	h.p.store = &nativeStore{root: t.TempDir()}
	h.params = object{"hostClientId": "test-client", "hostDeviceId": "test-device", "hostVersion": "test", "protocol": object{"version": 4, "minVersion": 4}, "directories": object{"data": dir, "logs": dir, "databasePath": filepath.Join(dir, "owned.db")}}
	h.call(t, "provider.initialize", h.params)
	executable, e := os.Executable()
	if e != nil {
		t.Fatal(e)
	}
	h.call(t, "instance.create", object{"route": h.route, "instanceKind": "agy", "displayName": "Test agy", "settings": object{"agyExecutable": executable}})
	h.call(t, "instance.start", object{"route": h.route})
	t.Cleanup(func() {
		h.p.shutdown()
		select {
		case e := <-h.errors:
			t.Error(e)
		default:
		}
	})
	return h
}
func (h *harness) call(t *testing.T, method string, params object) object {
	t.Helper()
	if e := validate(h.schemas.requests[method], params); e != nil {
		t.Fatalf("%s request: %v", method, e)
	}
	result, e := h.p.handle(method, params)
	if e != nil {
		t.Fatalf("%s: %v", method, e)
	}
	if e = validate(h.schemas.responses[method], result); e != nil {
		t.Fatalf("%s response: %v", method, e)
	}
	return result
}
func (h *harness) create(t *testing.T) object {
	t.Helper()
	r := h.call(t, "conversation.create", object{"route": h.route, "permissionLevel": "default", "workspaceRoot": os.TempDir()})
	return full(h.route, str(obj(obj(r["conversation"])["resource"])["nativeResourceId"]))
}
func (h *harness) turnParams(c object, id, text string) object {
	return object{"conversation": c, "clientRequestId": id, "capabilityRevision": h.p.capabilities["revision"], "input": object{"kind": "text", "text": text}, "selection": object{}}
}
func (h *harness) wait(t *testing.T, c object, status string) {
	t.Helper()
	deadline := time.Now().Add(8 * time.Second)
	for time.Now().Before(deadline) {
		h.p.mu.Lock()
		v, e := h.p.conversationLocked(c)
		current := ""
		if e == nil {
			current = str(v.Value["status"])
		}
		h.p.mu.Unlock()
		if current == status {
			return
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatalf("conversation did not reach %s", status)
}
func (h *harness) text(t *testing.T, c object) string {
	r := h.call(t, "conversation.get", object{"conversation": c})
	s := ""
	for _, i := range array(r["items"]) {
		item := obj(i)
		if item["role"] == "assistant" {
			for _, v := range array(item["contents"]) {
				s += str(obj(v)["text"])
			}
		}
	}
	return s
}
func TestSharedProcessSessionsCancelAndIdempotency(t *testing.T) {
	launches := filepath.Join(t.TempDir(), "launches")
	t.Setenv("AGY_FIXTURE_LAUNCHES", launches)
	h := newHarness(t, t.TempDir())
	a := h.p.client
	c1, c2 := h.create(t), h.create(t)
	first := h.call(t, "turn.start", h.turnParams(c1, "same-id", "wait"))
	duplicate := h.call(t, "turn.start", h.turnParams(c1, "same-id", "wait"))
	if obj(obj(first["turn"])["resource"])["nativeResourceId"] != obj(obj(duplicate["turn"])["resource"])["nativeResourceId"] {
		t.Fatal("duplicate turn executed")
	}
	if _, e := h.p.handle("turn.start", h.turnParams(c1, "same-id", "changed")); e == nil {
		t.Fatal("idempotency conflict accepted")
	}
	h.call(t, "turn.start", h.turnParams(c2, "second", "independent"))
	h.wait(t, c2, "idle")
	turn := full(h.route, str(obj(obj(first["turn"])["resource"])["nativeResourceId"]))
	if _, e := h.p.handle("turn.interrupt", object{"conversation": c2, "turn": turn}); e == nil {
		t.Fatal("cross-session cancellation accepted")
	}
	r := h.call(t, "turn.interrupt", object{"conversation": c1, "turn": turn})
	if obj(r["turn"])["status"] != "interrupted" {
		t.Fatal(r)
	}
	if h.p.client != a {
		t.Fatal("cancelling one session replaced shared ACP")
	}
	if !strings.Contains(h.text(t, c2), "independent") {
		t.Fatal("other session lost output")
	}
	h.call(t, "turn.start", h.turnParams(c1, "third", "after cancel"))
	h.wait(t, c1, "idle")
	b, _ := os.ReadFile(launches)
	if len(strings.Fields(string(b))) != 1 {
		t.Fatalf("expected one ACP process: %s", b)
	}
}
func TestApprovalStreamHistoryAndRestart(t *testing.T) {
	dir := t.TempDir()
	h := newHarness(t, dir)
	c := h.create(t)
	h.call(t, "turn.start", h.turnParams(c, "approval-turn", "approval"))
	h.wait(t, c, "waiting-approval")
	h.p.mu.Lock()
	var approval object
	for _, a := range h.p.approvals {
		approval = full(h.route, str(obj(a.value["resource"])["nativeResourceId"]))
	}
	h.p.mu.Unlock()
	h.call(t, "approval.resolve", object{"approval": approval, "decision": "approve"})
	h.wait(t, c, "idle")
	if !strings.Contains(h.text(t, c), "permission:allow-once") {
		t.Fatal("approve became persistent permission")
	}
	h.call(t, "approval.resolve", object{"approval": approval, "decision": "approve"})
	h.call(t, "turn.start", h.turnParams(c, "second", "second response"))
	h.wait(t, c, "idle")
	page := h.call(t, "conversation.get", object{"conversation": c, "limit": 1})
	cursor := str(obj(page["pageInfo"])["nextCursor"])
	if cursor == "" {
		t.Fatal("missing history cursor")
	}
	h.call(t, "conversation.get", object{"conversation": c, "limit": 1, "cursor": cursor})
	c2 := h.create(t)
	if _, e := h.p.handle("conversation.get", object{"conversation": c2, "cursor": cursor}); e == nil {
		t.Fatal("cross-session cursor accepted")
	}
	h.p.shutdown()
	restored := newHarness(t, dir)
	if !strings.Contains(restored.text(t, c), "second response") {
		t.Fatal("history lost after Provider restart")
	}
	restored.call(t, "conversation.acquireInteraction", object{"conversation": c})
	restored.call(t, "turn.start", restored.turnParams(c, "third", "after resume"))
	restored.wait(t, c, "idle")
	if !strings.Contains(restored.text(t, c), "after resume") {
		t.Fatal("native resume failed")
	}
	// Persisted idempotency survives process restart and never sends again.
	duplicate := restored.call(t, "turn.start", restored.turnParams(c, "second", "second response"))
	if obj(duplicate["turn"])["status"] != "completed" {
		t.Fatal(duplicate)
	}
}
func TestProcessFailureFailsAllActiveSessions(t *testing.T) {
	h := newHarness(t, t.TempDir())
	c1, c2 := h.create(t), h.create(t)
	h.call(t, "turn.start", h.turnParams(c1, "one", "wait"))
	h.call(t, "turn.start", h.turnParams(c2, "two", "crash"))
	h.wait(t, c1, "error")
	h.wait(t, c2, "error")
	h.p.mu.Lock()
	defer h.p.mu.Unlock()
	if h.p.client != nil {
		t.Fatal("dead ACP retained")
	}
	for _, c := range h.p.conversations {
		if c.active != nil {
			t.Fatal("active turn leaked")
		}
	}
}
func TestHeartbeatAndUnsupportedSelections(t *testing.T) {
	h := newHarness(t, t.TempDir())
	params := object{"sequence": 1, "hostSessionId": "session", "clients": object{"revision": 1, "connections": []any{}}, "instances": []any{h.route}}
	h.call(t, "provider.ping", params)
	if _, e := h.p.handle("provider.ping", params); e == nil {
		t.Fatal("duplicate heartbeat accepted")
	}
	params = clone(params)
	params["sequence"] = 2
	obj(params["clients"])["connections"] = []any{object{"connectionId": "different", "clientId": "other"}}
	if _, e := h.p.handle("provider.ping", params); e == nil {
		t.Fatal("changed snapshot with same revision accepted")
	}
	if _, e := h.p.handle("conversation.create", object{"route": h.route, "permissionLevel": "bypass"}); e == nil {
		t.Fatal("unknown mode accepted")
	}
	c := h.create(t)
	input := h.turnParams(c, "unknown-model", "hi")
	input["selection"] = object{"model": object{"kind": "flat", "modelId": "unknown"}}
	if _, e := h.p.handle("turn.start", input); e == nil {
		t.Fatal("unknown model accepted")
	}
}

func TestInstalledSDKManifestAndLFFraming(t *testing.T) {
	c, e := loadContracts()
	if e != nil {
		t.Fatal(e)
	}
	b, e := os.ReadFile("codepet-provider.json")
	if e != nil {
		t.Fatal(e)
	}
	var manifest object
	if e = json.Unmarshal(b, &manifest); e != nil {
		t.Fatal(e)
	}
	if e = validate(c.manifest, manifest); e != nil {
		t.Fatal(e)
	}
	scanner := bufio.NewScanner(strings.NewReader(`{"valid":"json"}`))
	scanner.Split(splitLF)
	if scanner.Scan() || scanner.Err() == nil {
		t.Fatal("unterminated record accepted")
	}
	scanner = bufio.NewScanner(strings.NewReader("{\"text\":\"A\u2028B\"}\n"))
	scanner.Split(splitLF)
	if !scanner.Scan() {
		t.Fatal(scanner.Err())
	}
}
func TestHostTransportFailuresReapOwnedACP(t *testing.T) {
	for _, failure := range []string{"stdin-eof", "stdout-closed", "invalid-json", "unterminated-json"} {
		t.Run(failure, func(t *testing.T) {
			launchFile := filepath.Join(t.TempDir(), "launches")
			t.Setenv("AGY_FIXTURE_LAUNCHES", launchFile)
			binary, e := os.Executable()
			if e != nil {
				t.Fatal(e)
			}
			cmd := exec.Command(binary, "provider-helper")
			cmd.Env = append(os.Environ(), "CODEPET_PROVIDER_TRANSPORT=stdio-jsonrpc-v1")
			stdin, _ := cmd.StdinPipe()
			stdout, _ := cmd.StdoutPipe()
			cmd.Stderr = io.Discard
			if e = cmd.Start(); e != nil {
				t.Fatal(e)
			}
			defer cmd.Process.Kill()
			reader := bufio.NewReader(stdout)
			sequence := 0
			call := func(method string, params object) object {
				t.Helper()
				sequence++
				id := fmt.Sprint(sequence)
				b, _ := json.Marshal(object{"jsonrpc": "2.0", "id": id, "method": method, "params": params})
				if _, e := stdin.Write(append(b, '\n')); e != nil {
					t.Fatal(e)
				}
				for {
					line, e := reader.ReadBytes('\n')
					if e != nil {
						t.Fatal(e)
					}
					var response object
					_ = json.Unmarshal(line, &response)
					if response["id"] == id {
						if response["error"] != nil {
							t.Fatal(response)
						}
						return obj(response["result"])
					}
				}
			}
			dir := t.TempDir()
			route := object{"deviceId": "host-test", "providerPluginId": pluginID, "providerInstanceId": "host"}
			call("provider.initialize", object{"hostClientId": "host", "hostDeviceId": "host-test", "hostVersion": "test", "protocol": object{"version": 4, "minVersion": 4}, "directories": object{"data": dir, "logs": dir, "databasePath": filepath.Join(dir, "data.db")}})
			call("instance.create", object{"route": route, "instanceKind": "agy", "displayName": "host", "settings": object{"agyExecutable": binary}})
			call("instance.start", object{"route": route})
			b, e := os.ReadFile(launchFile)
			if e != nil {
				t.Fatal(e)
			}
			pid, e := strconv.Atoi(strings.TrimSpace(string(b)))
			if e != nil {
				t.Fatal(e)
			}
			switch failure {
			case "stdin-eof":
				stdin.Close()
			case "stdout-closed":
				stdout.Close()
				b, _ := json.Marshal(object{"jsonrpc": "2.0", "id": "after-close", "method": "provider.describe", "params": object{}})
				_, _ = stdin.Write(append(b, '\n'))
			case "invalid-json":
				_, _ = stdin.Write([]byte("invalid-json\n"))
			case "unterminated-json":
				_, _ = stdin.Write([]byte(`{"jsonrpc":"2.0","id":"partial","method":"provider.describe","params":{}}`))
				stdin.Close()
			}
			done := make(chan error, 1)
			go func() { done <- cmd.Wait() }()
			select {
			case <-done:
			case <-time.After(8 * time.Second):
				t.Fatal("Provider did not exit after transport failure")
			}
			child, _ := os.FindProcess(pid)
			if child.Signal(syscall.Signal(0)) == nil {
				t.Fatalf("owned ACP child %d survived %s", pid, failure)
			}
		})
	}
}
func TestImmediateCancelDoesNotLeaveLatePrompt(t *testing.T) {
	h := newHarness(t, t.TempDir())
	c := h.create(t)
	for n := 0; n < 12; n++ {
		result := h.call(t, "turn.start", h.turnParams(c, fmt.Sprint("instant-", n), "wait"))
		turn := full(h.route, str(obj(obj(result["turn"])["resource"])["nativeResourceId"]))
		reply := h.call(t, "turn.interrupt", object{"conversation": c, "turn": turn})
		if obj(reply["turn"])["status"] != "interrupted" {
			t.Fatal(reply)
		}
	}
	h.call(t, "turn.start", h.turnParams(c, "after-instant-cancel", "works"))
	h.wait(t, c, "idle")
	if !strings.Contains(h.text(t, c), "works") {
		t.Fatal("session stalled after immediate cancel")
	}
}
