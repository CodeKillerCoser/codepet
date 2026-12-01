package main

import (
	"bufio"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/signal"
	"syscall"
	"time"
	"unicode/utf8"
)

func main() {
	if e := run(); e != nil {
		fmt.Fprintln(os.Stderr, "codepet-agy-hub:", e)
		os.Exit(1)
	}
}
func run() error {
	if len(os.Args) > 1 && os.Args[1] == "--version" {
		fmt.Println(version)
		return nil
	}
	if os.Getenv("CODEPET_PROVIDER_TRANSPORT") != "stdio-jsonrpc-v1" {
		return errors.New("unsupported CODEPET_PROVIDER_TRANSPORT; expected stdio-jsonrpc-v1")
	}
	schemas, e := loadContracts()
	if e != nil {
		return e
	}
	fatal := make(chan error, 1)
	die := func(e error) {
		select {
		case fatal <- e:
		default:
		}
	}
	type outbound struct {
		message object
		ack     chan struct{}
	}
	output := make(chan outbound, 256)
	writerDone := make(chan struct{})
	// A bounded serialized writer preserves record integrity and prevents a
	// blocked Host output pipe from preventing owned-process cleanup.
	go func() {
		defer close(writerDone)
		for record := range output {
			if record.ack != nil {
				close(record.ack)
				continue
			}
			b, e := json.Marshal(record.message)
			if e == nil && len(b) >= maxRecord {
				e = errors.New("Host output record too large")
			}
			if e == nil {
				_ = os.Stdout.SetWriteDeadline(time.Now().Add(5 * time.Second))
				_, e = os.Stdout.Write(append(b, '\n'))
			}
			if e != nil {
				die(e)
				return
			}
		}
	}()
	send := func(msg object) error {
		select {
		case <-writerDone:
			return errors.New("Host writer stopped")
		default:
		}
		select {
		case output <- outbound{message: msg}:
			return nil
		default:
			return errors.New("Host output queue exceeded")
		}
	}
	p := newProvider(schemas, send, die)
	defer p.shutdown()
	input := make(chan rpcMessage, 64)
	go func() {
		scanner := bufio.NewScanner(os.Stdin)
		scanner.Buffer(make([]byte, 65536), maxRecord)
		scanner.Split(splitLF)
		defer close(input)
		for scanner.Scan() {
			b := scanner.Bytes()
			var m rpcMessage
			if !utf8.Valid(b) || json.Unmarshal(b, &m) != nil {
				die(errors.New("invalid Host JSON record"))
				return
			}
			select {
			case input <- m:
			case <-writerDone:
				return
			}
		}
		if e := scanner.Err(); e != nil {
			die(e)
		} else {
			die(io.EOF)
		}
	}()
	signals := make(chan os.Signal, 1)
	signal.Notify(signals, os.Interrupt, syscall.SIGTERM)
	defer signal.Stop(signals)
	normalSlots := make(chan struct{}, 32)
	controlSlots := make(chan struct{}, 8)
	for {
		select {
		case e := <-fatal:
			if e == io.EOF {
				return nil
			}
			return e
		case <-signals:
			return nil
		case m, ok := <-input:
			if !ok {
				return nil
			}
			var id string
			if m.JSONRPC != "2.0" || json.Unmarshal(m.ID, &id) != nil || id == "" || m.Method == "" {
				if e = send(object{"jsonrpc": "2.0", "id": nil, "error": &rpcError{Code: -32600, Message: "invalid JSON-RPC request"}}); e != nil {
					return e
				}
				continue
			}
			slots := normalSlots
			switch m.Method {
			case "provider.ping", "turn.interrupt", "approval.resolve", "instance.stop", "instance.destroy", "provider.shutdown":
				slots = controlSlots
			}
			select {
			case slots <- struct{}{}:
			default:
				_ = send(object{"jsonrpc": "2.0", "id": id, "error": protocolError("overloaded", "Provider request capacity exceeded")})
				continue
			}
			go func(m rpcMessage, id string, slots chan struct{}) {
				defer func() { <-slots }()
				var result object
				var err error
				if schema := schemas.requests[m.Method]; schema == nil {
					err = &rpcError{Code: -32601, Message: "unknown method"}
				} else if v := validate(schema, m.Params); v != nil {
					err = &rpcError{Code: -32602, Message: "invalid params", Data: object{"code": "invalid_request", "message": v.Error(), "retryable": false}}
				} else {
					result, err = p.handle(m.Method, m.Params)
				}
				if err == nil {
					if e := validate(schemas.responses[m.Method], result); e != nil {
						err = fmt.Errorf("invalid %s response: %w", m.Method, e)
					}
				}
				response := object{"jsonrpc": "2.0", "id": id}
				if err != nil {
					var rpc *rpcError
					if !errors.As(err, &rpc) {
						rpc = protocolError("agy_error", err.Error())
					}
					response["error"] = rpc
				} else {
					response["result"] = result
				}
				if e := send(response); e != nil {
					die(e)
				}
				if m.Method == "provider.shutdown" && err == nil {
					go func() {
						ack := make(chan struct{})
						select {
						case output <- outbound{ack: ack}:
						case <-writerDone:
							die(io.EOF)
							return
						}
						select {
						case <-ack:
							die(io.EOF)
						case <-writerDone:
							die(io.EOF)
						}
					}()
				}
			}(m, id, slots)
		}
	}
}
