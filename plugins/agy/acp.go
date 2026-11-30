package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"sync"
	"sync/atomic"
	"time"
	"unicode/utf8"
)

const maxRecord = 16 * 1024 * 1024

type rpcMessage struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      json.RawMessage `json:"id,omitempty"`
	Method  string          `json:"method,omitempty"`
	Params  object          `json:"params,omitempty"`
	Result  json.RawMessage `json:"result,omitempty"`
	Error   *rpcError       `json:"error,omitempty"`
}
type rpcError struct {
	Code    int    `json:"code"`
	Message string `json:"message"`
	Data    any    `json:"data,omitempty"`
}

func (e *rpcError) Error() string { return e.Message }

type acpClient struct {
	cmd        *exec.Cmd
	stdin      io.WriteCloser
	writeMu    sync.Mutex
	mu         sync.Mutex
	pending    map[string]chan rpcMessage
	next       atomic.Uint64
	done       chan struct{}
	once       sync.Once
	exited     chan struct{}
	generation string
	info       object
	onUpdate   func(*acpClient, object)
	onRequest  func(*acpClient, rpcMessage)
	onClose    func(*acpClient)
}

func resolveAgy(config string) (string, error) {
	if config != "" {
		return exec.LookPath(config)
	}
	if p, e := exec.LookPath("agy"); e == nil {
		return p, nil
	}
	home, _ := os.UserHomeDir()
	for _, p := range []string{filepath.Join(home, ".local/bin/agy"), "/opt/homebrew/bin/agy", "/usr/local/bin/agy"} {
		if f, e := os.Stat(p); e == nil && !f.IsDir() {
			return p, nil
		}
	}
	return "", fmt.Errorf("agy not found; install Antigravity CLI or set agyExecutable")
}
func launchACP(executable string, update func(*acpClient, object), request func(*acpClient, rpcMessage), closed func(*acpClient)) (*acpClient, error) {
	// One shared server. Never pass --process-per-session or internal --worker.
	cmd := exec.Command(executable, "acp")
	cmd.Stderr = os.Stderr
	prepareProcess(cmd)
	stdin, e := cmd.StdinPipe()
	if e != nil {
		return nil, e
	}
	stdout, e := cmd.StdoutPipe()
	if e != nil {
		stdin.Close()
		return nil, e
	}
	a := &acpClient{cmd: cmd, stdin: stdin, pending: map[string]chan rpcMessage{}, done: make(chan struct{}), exited: make(chan struct{}), generation: newID(), onUpdate: update, onRequest: request, onClose: closed}
	if e = cmd.Start(); e != nil {
		stdin.Close()
		stdout.Close()
		return nil, e
	}
	go a.read(stdout)
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	info, e := a.call(ctx, "initialize", object{"protocolVersion": 1, "clientCapabilities": object{}, "clientInfo": object{"name": "codepet-agy-go", "title": "Code Pet agy", "version": version}})
	if e != nil {
		a.close()
		return nil, e
	}
	if number(info["protocolVersion"]) != 1 {
		a.close()
		return nil, fmt.Errorf("unsupported ACP version %v", info["protocolVersion"])
	}
	a.info = info
	return a, nil
}
func (a *acpClient) read(r io.Reader) {
	scanner := bufio.NewScanner(r)
	scanner.Buffer(make([]byte, 65536), maxRecord)
	scanner.Split(splitLF)
	for scanner.Scan() {
		b := scanner.Bytes()
		if !utf8.Valid(b) {
			break
		}
		var m rpcMessage
		if e := json.Unmarshal(b, &m); e != nil || m.JSONRPC != "2.0" {
			break
		}
		if m.Method != "" {
			if len(m.ID) > 0 {
				go a.onRequest(a, m)
			} else if m.Method == "session/update" {
				a.onUpdate(a, m.Params)
			}
		} else {
			a.mu.Lock()
			ch := a.pending[string(m.ID)]
			delete(a.pending, string(m.ID))
			a.mu.Unlock()
			if ch != nil {
				ch <- m
			}
		}
	}
	a.fail()
	killProcess(a.cmd)
	_ = a.cmd.Wait()
	close(a.exited)
}
func (a *acpClient) fail() { a.once.Do(func() { close(a.done); a.onClose(a) }) }
func (a *acpClient) send(m any) error {
	b, e := json.Marshal(m)
	if e != nil {
		return e
	}
	if len(b) >= maxRecord {
		return errors.New("ACP record too large")
	}
	a.writeMu.Lock()
	defer a.writeMu.Unlock()
	select {
	case <-a.done:
		return errors.New("agy ACP disconnected")
	default:
	}
	if f, ok := a.stdin.(*os.File); ok {
		_ = f.SetWriteDeadline(time.Now().Add(5 * time.Second))
	}
	_, e = a.stdin.Write(append(b, '\n'))
	if e != nil {
		go a.fail()
		killProcess(a.cmd)
	}
	return e
}

// begin writes a request before returning its waiter. This gives cancellation a
// short per-turn send gate without holding it for the lifetime of the prompt.
func (a *acpClient) begin(method string, params object) (func(context.Context) (object, error), error) {
	id := a.next.Add(1)
	key := fmt.Sprint(id)
	ch := make(chan rpcMessage, 1)
	a.mu.Lock()
	a.pending[key] = ch
	a.mu.Unlock()
	cleanup := func() { a.mu.Lock(); delete(a.pending, key); a.mu.Unlock() }
	if e := a.send(object{"jsonrpc": "2.0", "id": id, "method": method, "params": params}); e != nil {
		cleanup()
		return nil, e
	}
	return func(ctx context.Context) (object, error) {
		defer cleanup()
		select {
		case m := <-ch:
			if m.Error != nil {
				return nil, m.Error
			}
			var result object
			if e := json.Unmarshal(m.Result, &result); e != nil || result == nil {
				return nil, errors.New("invalid ACP result")
			}
			return result, nil
		case <-ctx.Done():
			return nil, fmt.Errorf("%s result unknown: %w", method, ctx.Err())
		case <-a.done:
			return nil, errors.New("agy ACP disconnected; request result unknown")
		}
	}, nil
}
func (a *acpClient) call(ctx context.Context, method string, params object) (object, error) {
	wait, e := a.begin(method, params)
	if e != nil {
		return nil, e
	}
	return wait(ctx)
}
func (a *acpClient) notify(method string, params object) error {
	return a.send(object{"jsonrpc": "2.0", "method": method, "params": params})
}
func (a *acpClient) reply(m rpcMessage, result object, rpcErr *rpcError) error {
	out := object{"jsonrpc": "2.0", "id": m.ID}
	if rpcErr != nil {
		out["error"] = rpcErr
	} else {
		out["result"] = result
	}
	return a.send(out)
}
func (a *acpClient) close() {
	// Kill the owned process tree and wait for the reader/reaper. Closing a remote
	// page never calls this; only lifecycle shutdown/last-instance stop does.
	killProcess(a.cmd)
	select {
	case <-a.exited:
	case <-time.After(5 * time.Second):
	}
	_ = a.stdin.Close()
}

// An EOF fragment is not a complete JSONL record, even when valid JSON.
func splitLF(data []byte, atEOF bool) (int, []byte, error) {
	if i := bytes.IndexByte(data, '\n'); i >= 0 {
		return i + 1, data[:i], nil
	}
	if atEOF && len(data) > 0 {
		return 0, nil, errors.New("unterminated JSONL record")
	}
	return 0, nil, nil
}
