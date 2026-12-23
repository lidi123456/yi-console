package ycp

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

type testRPCFrame struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      json.RawMessage `json:"id"`
	Method  string          `json:"method"`
	Params  map[string]any  `json:"params"`
	Result  map[string]any  `json:"result"`
	Error   *struct {
		Code    int    `json:"code"`
		Message string `json:"message"`
	} `json:"error"`
}

type mockStdioDaemon struct {
	t *testing.T

	daemonToConnR *io.PipeReader
	daemonToConnW *io.PipeWriter
	connToDaemonR *io.PipeReader
	connToDaemonW *io.PipeWriter

	writeMu sync.Mutex

	mu         sync.Mutex
	handlers   map[string]func(params map[string]any) (any, error)
	frames     []testRPCFrame
	frameCh    chan testRPCFrame
	readerDone chan struct{}
	closed     bool
}

func newMockStdioDaemon(t *testing.T) *mockStdioDaemon {
	t.Helper()
	d2cR, d2cW := io.Pipe()
	c2dR, c2dW := io.Pipe()
	d := &mockStdioDaemon{
		t:             t,
		daemonToConnR: d2cR,
		daemonToConnW: d2cW,
		connToDaemonR: c2dR,
		connToDaemonW: c2dW,
		handlers:      make(map[string]func(params map[string]any) (any, error)),
		frameCh:       make(chan testRPCFrame, 256),
		readerDone:    make(chan struct{}),
	}

	d.handlers["initialize"] = func(params map[string]any) (any, error) {
		return map[string]any{
			"protocolVersion": "1.0",
			"serverInfo":      map[string]any{"name": "yi-agentd", "version": "test"},
			"connectorId":     "conn_go_1",
			"sessionId":       "sess_go_1",
			"heartbeatMs":     30000,
			"bindings": []map[string]any{
				{
					"bindingId": "bind_1",
					"botId":     "bot_1",
					"botName":   "Bot One",
					"enabled":   true,
					"scopes":    []string{"inbox:write", "outbox:write", "kv:access"},
					"meta":      map[string]any{"chatId": "c_1"},
				},
			},
			"pendingOutbox": 0,
		}, nil
	}
	d.handlers["ping"] = func(params map[string]any) (any, error) {
		return map[string]any{"serverTime": time.Now().UnixMilli()}, nil
	}
	d.handlers["status/report"] = func(params map[string]any) (any, error) {
		return map[string]any{"ok": true}, nil
	}
	d.handlers["outbox/ack"] = func(params map[string]any) (any, error) {
		return map[string]any{"ok": true}, nil
	}
	d.handlers["outbox/nack"] = func(params map[string]any) (any, error) {
		return map[string]any{"ok": true}, nil
	}

	go d.readLoop()
	t.Cleanup(func() { d.Close() })
	return d
}

func (d *mockStdioDaemon) onRequest(method string, fn func(params map[string]any) (any, error)) {
	d.mu.Lock()
	d.handlers[method] = fn
	d.mu.Unlock()
}

func (d *mockStdioDaemon) readLoop() {
	defer close(d.readerDone)
	sc := bufio.NewScanner(d.connToDaemonR)
	sc.Buffer(make([]byte, 64*1024), 4*1024*1024)
	for sc.Scan() {
		line := sc.Text()
		if line == "" {
			continue
		}
		var frame testRPCFrame
		if err := json.Unmarshal([]byte(line), &frame); err != nil {
			continue
		}
		d.mu.Lock()
		d.frames = append(d.frames, frame)
		handler := d.handlers[frame.Method]
		d.mu.Unlock()

		select {
		case d.frameCh <- frame:
		default:
		}

		if frame.Method != "" && len(frame.ID) > 0 && string(frame.ID) != "null" {
			if handler != nil {
				res, err := handler(frame.Params)
				if err != nil {
					_ = d.sendFrame(map[string]any{
						"jsonrpc": "2.0",
						"id":      frame.ID,
						"error":   map[string]any{"code": -32000, "message": err.Error()},
					})
				} else {
					_ = d.sendFrame(map[string]any{
						"jsonrpc": "2.0",
						"id":      frame.ID,
						"result":  res,
					})
				}
			} else {
				_ = d.sendFrame(map[string]any{
					"jsonrpc": "2.0",
					"id":      frame.ID,
					"error":   map[string]any{"code": -32601, "message": "unknown method: " + frame.Method},
				})
			}
		}
	}
}

func (d *mockStdioDaemon) sendFrame(v any) error {
	b, err := json.Marshal(v)
	if err != nil {
		return err
	}
	d.writeMu.Lock()
	defer d.writeMu.Unlock()
	_, err = io.WriteString(d.daemonToConnW, string(b)+"\n")
	return err
}

func (d *mockStdioDaemon) sendRawLine(line string) error {
	d.writeMu.Lock()
	defer d.writeMu.Unlock()
	_, err := io.WriteString(d.daemonToConnW, line+"\n")
	return err
}

func (d *mockStdioDaemon) waitForFrame(pred func(testRPCFrame) bool, timeout time.Duration) (testRPCFrame, error) {
	deadline := time.NewTimer(timeout)
	defer deadline.Stop()
	for {
		d.mu.Lock()
		for _, f := range d.frames {
			if pred(f) {
				d.mu.Unlock()
				return f, nil
			}
		}
		d.mu.Unlock()

		select {
		case <-deadline.C:
			return testRPCFrame{}, errors.New("timed out waiting for matching frame")
		case <-d.frameCh:
		}
	}
}

func (d *mockStdioDaemon) waitForFrames(pred func(testRPCFrame) bool, count int, timeout time.Duration) ([]testRPCFrame, error) {
	deadline := time.NewTimer(timeout)
	defer deadline.Stop()
	for {
		d.mu.Lock()
		var matched []testRPCFrame
		for _, f := range d.frames {
			if pred(f) {
				matched = append(matched, f)
			}
		}
		d.mu.Unlock()
		if len(matched) >= count {
			return matched, nil
		}

		select {
		case <-deadline.C:
			return matched, fmt.Errorf("timed out waiting for %d frames (got %d)", count, len(matched))
		case <-d.frameCh:
		}
	}
}

func (d *mockStdioDaemon) Close() {
	d.mu.Lock()
	if d.closed {
		d.mu.Unlock()
		return
	}
	d.closed = true
	d.mu.Unlock()

	_ = d.daemonToConnW.Close()
	_ = d.daemonToConnR.Close()
	_ = d.connToDaemonW.Close()
	_ = d.connToDaemonR.Close()
	<-d.readerDone
}

func startSession(t *testing.T, c *Connector, d *mockStdioDaemon) (context.CancelFunc, <-chan error) {
	t.Helper()
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() {
		done <- c.RunStdio(ctx, d.daemonToConnR, d.connToDaemonW)
	}()
	if _, err := d.waitForFrame(func(f testRPCFrame) bool {
		return f.Method == "notifications/initialized"
	}, 3*time.Second); err != nil {
		cancel()
		t.Fatalf("handshake did not complete: %v", err)
	}
	return cancel, done
}

func TestHandshakeAndGetters(t *testing.T) {
	d := newMockStdioDaemon(t)
	c := New("go-sdk-test", "1.0.0", []string{"inbox", "outbox", "context.read"}, "ycp_v1_go.secret")
	c.OnMedia = func(ctx context.Context, params map[string]any) (map[string]any, error) {
		return map[string]any{"mimeType": "text/plain"}, nil
	}

	cancel, done := startSession(t, c, d)
	defer func() {
		cancel()
		<-done
	}()

	initFrame, err := d.waitForFrame(func(f testRPCFrame) bool { return f.Method == "initialize" }, 2*time.Second)
	if err != nil {
		t.Fatalf("missing initialize frame: %v", err)
	}
	clientInfo, ok := initFrame.Params["clientInfo"].(map[string]any)
	if !ok {
		t.Fatalf("expected clientInfo map, got %T", initFrame.Params["clientInfo"])
	}
	if gotLang, _ := clientInfo["language"].(string); gotLang != "go" {
		t.Fatalf("clientInfo.language = %q, want %q", gotLang, "go")
	}
	gotPID, _ := clientInfo["pid"].(float64)
	if int(gotPID) != os.Getpid() {
		t.Fatalf("clientInfo.pid = %v, want %d", gotPID, os.Getpid())
	}

	capsRaw, _ := initFrame.Params["capabilities"].([]any)
	capSet := make(map[string]bool, len(capsRaw))
	for _, item := range capsRaw {
		if s, ok := item.(string); ok {
			capSet[s] = true
		}
	}
	if !capSet["resources.context"] || !capSet["resources.media"] {
		t.Fatalf("expected normalized resources.context and auto-added resources.media, got %v", capsRaw)
	}
	if capSet["context.read"] {
		t.Fatalf("expected alias context.read to be normalized, got %v", capsRaw)
	}

	if got := c.ConnectorID(); got != "conn_go_1" {
		t.Fatalf("ConnectorID() = %q, want %q", got, "conn_go_1")
	}
	if got := c.SessionID(); got != "sess_go_1" {
		t.Fatalf("SessionID() = %q, want %q", got, "sess_go_1")
	}

	bindings := c.Bindings()
	if len(bindings) != 1 || bindings[0].BotID != "bot_1" || bindings[0].BindingID != "bind_1" {
		t.Fatalf("unexpected Bindings(): %+v", bindings)
	}
	// Mutating the returned snapshot must not affect Connector internal state.
	bindings[0].BotID = "mutated"
	bindings[0].Scopes[0] = "mutated:scope"
	bindings[0].Meta["chatId"] = "mutated_chat"

	fresh := c.Bindings()
	if fresh[0].BotID != "bot_1" || fresh[0].Scopes[0] != "inbox:write" || fresh[0].Meta["chatId"] != "c_1" {
		t.Fatalf("Bindings() did not deep-copy state: %+v", fresh)
	}
}

func TestContextAndMediaDispatch(t *testing.T) {
	d := newMockStdioDaemon(t)
	d.onRequest("kv/get", func(params map[string]any) (any, error) {
		return map[string]any{"value": "cursor_42"}, nil
	})

	c := New("go-ctx-media", "1.0.0", nil, "ycp_v1_cm.secret")
	c.OnContext = func(ctx context.Context, params map[string]any) (map[string]any, error) {
		if params["fail"] == true {
			return nil, errors.New("thread unavailable")
		}
		// Verify invoking an outbound RPC inside OnContext does not deadlock the scanner.
		cur, ok, err := c.KvGet(ctx, "thread_cursor")
		if err != nil {
			return nil, err
		}
		return map[string]any{
			"messages": []map[string]any{
				{"id": "msg_1", "threadId": params["threadId"], "cursor": cur, "hasCursor": ok},
			},
		}, nil
	}
	c.OnMedia = func(ctx context.Context, params map[string]any) (map[string]any, error) {
		return map[string]any{
			"mimeType":   "image/png",
			"dataBase64": "iVBORw0KGgo=",
			"fetchRef":   params["fetchRef"],
		}, nil
	}

	cancel, done := startSession(t, c, d)
	defer func() {
		cancel()
		<-done
	}()

	tests := []struct {
		name      string
		id        string
		method    string
		params    any
		wantErr   int
		checkResp func(t *testing.T, f testRPCFrame)
	}{
		{
			name:   "context/read ok with nested kv/get",
			id:     "101",
			method: "context/read",
			params: map[string]any{"botId": "bot_1", "threadId": "th_7"},
			checkResp: func(t *testing.T, f testRPCFrame) {
				if f.Error != nil {
					t.Fatalf("unexpected error: %+v", f.Error)
				}
				msgs, _ := f.Result["messages"].([]any)
				if len(msgs) != 1 {
					t.Fatalf("expected 1 message, got %+v", f.Result)
				}
				first := msgs[0].(map[string]any)
				if first["threadId"] != "th_7" || first["cursor"] != "cursor_42" || first["hasCursor"] != true {
					t.Fatalf("unexpected context message: %+v", first)
				}
			},
		},
		{
			name:    "context/read handler error returns -32000",
			id:      "102",
			method:  "context/read",
			params:  map[string]any{"fail": true},
			wantErr: -32000,
		},
		{
			name:   "media/fetch ok",
			id:     "103",
			method: "media/fetch",
			params: map[string]any{"botId": "bot_1", "fetchRef": "att_9"},
			checkResp: func(t *testing.T, f testRPCFrame) {
				if f.Error != nil {
					t.Fatalf("unexpected error: %+v", f.Error)
				}
				if f.Result["mimeType"] != "image/png" || f.Result["fetchRef"] != "att_9" {
					t.Fatalf("unexpected media result: %+v", f.Result)
				}
			},
		},
		{
			name:    "unknown method returns -32601",
			id:      "104",
			method:  "custom/unknown",
			params:  map[string]any{},
			wantErr: -32601,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if err := d.sendFrame(map[string]any{
				"jsonrpc": "2.0",
				"id":      json.RawMessage(tc.id),
				"method":  tc.method,
				"params":  tc.params,
			}); err != nil {
				t.Fatalf("sendFrame failed: %v", err)
			}
			resp, err := d.waitForFrame(func(f testRPCFrame) bool {
				return f.Method == "" && string(f.ID) == tc.id
			}, 3*time.Second)
			if err != nil {
				t.Fatalf("waiting for response %s: %v", tc.id, err)
			}
			if tc.wantErr != 0 {
				if resp.Error == nil || resp.Error.Code != tc.wantErr {
					t.Fatalf("got error %+v, want code %d", resp.Error, tc.wantErr)
				}
				return
			}
			tc.checkResp(t, resp)
		})
	}
}

func TestParamsNullTolerance(t *testing.T) {
	d := newMockStdioDaemon(t)
	c := New("go-params-null", "1.0.0", nil, "ycp_v1_null.secret")
	c.OnContext = func(ctx context.Context, params map[string]any) (map[string]any, error) {
		return map[string]any{"paramCount": len(params)}, nil
	}

	cancel, done := startSession(t, c, d)
	defer func() {
		cancel()
		<-done
	}()

	cases := []struct {
		name     string
		id       string
		rawFrame string
		wantCode int
	}{
		{
			name:     "explicit null params tolerated",
			id:       "201",
			rawFrame: `{"jsonrpc":"2.0","id":201,"method":"context/read","params":null}`,
		},
		{
			name:     "omitted params tolerated",
			id:       "202",
			rawFrame: `{"jsonrpc":"2.0","id":202,"method":"context/read"}`,
		},
		{
			name:     "array params rejected with -32602",
			id:       "203",
			rawFrame: `{"jsonrpc":"2.0","id":203,"method":"context/read","params":[1,2]}`,
			wantCode: -32602,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if err := d.sendRawLine(tc.rawFrame); err != nil {
				t.Fatalf("sendRawLine: %v", err)
			}
			resp, err := d.waitForFrame(func(f testRPCFrame) bool {
				return f.Method == "" && string(f.ID) == tc.id
			}, 3*time.Second)
			if err != nil {
				t.Fatalf("waiting for response %s: %v", tc.id, err)
			}
			if tc.wantCode != 0 {
				if resp.Error == nil || resp.Error.Code != tc.wantCode {
					t.Fatalf("got error %+v, want %d", resp.Error, tc.wantCode)
				}
				return
			}
			if resp.Error != nil {
				t.Fatalf("unexpected error for %s: %+v", tc.name, resp.Error)
			}
			if resp.Result["paramCount"] != float64(0) {
				t.Fatalf("paramCount = %v, want 0", resp.Result["paramCount"])
			}
		})
	}
}

func TestOutboxErrorAndShutdownDrain(t *testing.T) {
	t.Run("OutboxError dispositions", func(t *testing.T) {
		d := newMockStdioDaemon(t)
		c := New("go-outbox-err", "1.0.0", nil, "ycp_v1_ob.secret")
		c.OnOutbox = func(ctx context.Context, env map[string]any) (string, error) {
			switch env["outboxId"] {
			case "ob_gone":
				return "", &OutboxError{Disposition: "gone", Message: "message deleted"}
			case "ob_perm":
				return "", OutboxError{Disposition: "permanent", Message: "invalid recipient"}
			case "ob_rate":
				return "", fmt.Errorf("upstream 429: %w", &OutboxError{
					Disposition:   "retryable",
					RetryAfterSec: 12,
					Message:       "rate limited",
				})
			case "ob_plain":
				return "", errors.New("transient io error")
			default:
				return "ext_ok", nil
			}
		}

		cancel, done := startSession(t, c, d)
		defer func() {
			cancel()
			<-done
		}()

		items := []struct {
			id            string
			lease         string
			wantDisp      string
			wantErr       string
			wantRetrySec  float64
			hasRetryAfter bool
		}{
			{"ob_gone", "lt_1", "gone", "message deleted", 0, false},
			{"ob_perm", "lt_2", "permanent", "invalid recipient", 0, false},
			{"ob_rate", "lt_3", "retryable", "rate limited", 12, true},
			{"ob_plain", "lt_4", "retryable", "transient io error", 0, false},
		}
		for _, it := range items {
			if err := d.sendFrame(map[string]any{
				"jsonrpc": "2.0",
				"method":  "notifications/outbox/deliver",
				"params":  map[string]any{"outboxId": it.id, "leaseToken": it.lease},
			}); err != nil {
				t.Fatalf("sendFrame: %v", err)
			}
		}

		nacks, err := d.waitForFrames(func(f testRPCFrame) bool { return f.Method == "outbox/nack" }, len(items), 3*time.Second)
		if err != nil {
			t.Fatalf("waitForFrames: %v", err)
		}
		byID := make(map[string]map[string]any, len(nacks))
		for _, f := range nacks {
			id, _ := f.Params["outboxId"].(string)
			byID[id] = f.Params
		}
		for _, it := range items {
			got := byID[it.id]
			if got == nil {
				t.Fatalf("missing outbox/nack for %s", it.id)
			}
			if got["disposition"] != it.wantDisp {
				t.Errorf("%s disposition = %v, want %q", it.id, got["disposition"], it.wantDisp)
			}
			if got["error"] != it.wantErr {
				t.Errorf("%s error = %v, want %q", it.id, got["error"], it.wantErr)
			}
			retryVal, exists := got["retryAfterSec"]
			if exists != it.hasRetryAfter {
				t.Errorf("%s retryAfterSec present = %v, want %v (val=%v)", it.id, exists, it.hasRetryAfter, retryVal)
			}
			if it.hasRetryAfter && retryVal != it.wantRetrySec {
				t.Errorf("%s retryAfterSec = %v, want %v", it.id, retryVal, it.wantRetrySec)
			}
		}
	})

	t.Run("WaitGroup drains in-flight outbox/ack before RunStdio returns", func(t *testing.T) {
		d := newMockStdioDaemon(t)
		started := make(chan struct{})
		release := make(chan struct{})

		c := New("go-outbox-drain", "1.0.0", nil, "ycp_v1_drain.secret")
		c.OnOutbox = func(ctx context.Context, env map[string]any) (string, error) {
			close(started)
			<-release
			return "ext_drained_99", nil
		}

		cancel, done := startSession(t, c, d)
		defer cancel()

		if err := d.sendFrame(map[string]any{
			"method":  "notifications/outbox/deliver",
			"params":  map[string]any{"outboxId": "ob_drain", "leaseToken": "lt_drain"},
		}); err != nil {
			t.Fatalf("sendFrame: %v", err)
		}

		select {
		case <-started:
		case <-time.After(3 * time.Second):
			t.Fatal("timed out waiting for OnOutbox to start")
		}

		// Cancel RunStdio while OnOutbox is still running; RunStdio must wait for handler + ack.
		cancel()
		select {
		case err := <-done:
			t.Fatalf("RunStdio returned early before in-flight outbox drained: %v", err)
		case <-time.After(30 * time.Millisecond):
		}

		close(release)

		ack, err := d.waitForFrame(func(f testRPCFrame) bool {
			return f.Method == "outbox/ack" && f.Params["outboxId"] == "ob_drain"
		}, 3*time.Second)
		if err != nil {
			t.Fatalf("expected in-flight outbox/ack during drain: %v", err)
		}
		if ack.Params["externalMessageId"] != "ext_drained_99" {
			t.Fatalf("externalMessageId = %v, want ext_drained_99", ack.Params["externalMessageId"])
		}

		select {
		case runErr := <-done:
			if !errors.Is(runErr, context.Canceled) {
				t.Fatalf("RunStdio returned %v, want context.Canceled", runErr)
			}
		case <-time.After(3 * time.Second):
			t.Fatal("timed out waiting for RunStdio to finish after drain")
		}
	})
}

func TestConcurrentBindingsAndOutboxRace(t *testing.T) {
	d := newMockStdioDaemon(t)
	var activeHandlers atomic.Int32
	var peakHandlers atomic.Int32

	c := New("go-race-test", "1.0.0", nil, "ycp_v1_race.secret")
	c.OnOutbox = func(ctx context.Context, env map[string]any) (string, error) {
		cur := activeHandlers.Add(1)
		for {
			prev := peakHandlers.Load()
			if cur <= prev || peakHandlers.CompareAndSwap(prev, cur) {
				break
			}
		}
		defer activeHandlers.Add(-1)
		time.Sleep(5 * time.Millisecond)
		id, _ := env["outboxId"].(string)
		return "ext_" + id, nil
	}

	const bindingUpdates = 30
	const outboxCount = 40

	lastBindingCh := make(chan struct{}, 1)
	c.OnBindingsUpdated = func(bindings []Binding) {
		if len(bindings) == 1 && bindings[0].BotID == fmt.Sprintf("bot_%d", bindingUpdates-1) {
			select {
			case lastBindingCh <- struct{}{}:
			default:
			}
		}
	}

	cancel, done := startSession(t, c, d)
	defer cancel()

	// Concurrent readers hammering getters under -race while updates and outbox deliveries fly.
	stopReaders := make(chan struct{})
	var stopOnce sync.Once
	var readerWG sync.WaitGroup
	stopAllReaders := func() {
		stopOnce.Do(func() { close(stopReaders) })
		readerWG.Wait()
	}
	defer stopAllReaders()
	for i := 0; i < 4; i++ {
		readerWG.Add(1)
		go func() {
			defer readerWG.Done()
			for {
				select {
				case <-stopReaders:
					return
				default:
					_ = c.ConnectorID()
					_ = c.SessionID()
					bs := c.Bindings()
					if len(bs) > 0 && bs[0].Meta != nil {
						bs[0].Meta["mut"] = "safe"
					}
					_ = c.GetBindings()
					_ = c.HeartbeatInterval()
				}
			}
		}()
	}

	for i := 0; i < outboxCount; i++ {
		if err := d.sendFrame(map[string]any{
			"jsonrpc": "2.0",
			"method":  "notifications/outbox/deliver",
			"params":  map[string]any{"outboxId": fmt.Sprintf("ob_%d", i), "leaseToken": fmt.Sprintf("lt_%d", i)},
		}); err != nil {
			t.Fatalf("send outbox %d: %v", i, err)
		}
		if i < bindingUpdates {
			if err := d.sendFrame(map[string]any{
				"jsonrpc": "2.0",
				"method":  "notifications/bindings/updated",
				"params": map[string]any{
					"bindings": []map[string]any{
						{
							"bindingId": fmt.Sprintf("bind_%d", i),
							"botId":     fmt.Sprintf("bot_%d", i),
							"botName":   fmt.Sprintf("Bot %d", i),
							"enabled":   true,
							"scopes":    []string{"inbox:write", "outbox:write"},
							"meta":      map[string]any{"seq": i},
						},
					},
				},
			}); err != nil {
				t.Fatalf("send binding %d: %v", i, err)
			}
		}
	}

	if _, err := d.waitForFrames(func(f testRPCFrame) bool { return f.Method == "outbox/ack" }, outboxCount, 5*time.Second); err != nil {
		t.Fatalf("waiting for %d outbox/ack frames: %v", outboxCount, err)
	}
	select {
	case <-lastBindingCh:
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for final bindings update")
	}

	stopAllReaders()

	if peak := peakHandlers.Load(); peak > maxConcurrentHandlers {
		t.Fatalf("peak concurrent outbox handlers = %d, exceeded bound %d", peak, maxConcurrentHandlers)
	}
	finalBindings := c.Bindings()
	wantLast := fmt.Sprintf("bot_%d", bindingUpdates-1)
	if len(finalBindings) != 1 || finalBindings[0].BotID != wantLast {
		t.Fatalf("final Bindings() = %+v, want botId %q", finalBindings, wantLast)
	}

	cancel()
	<-done
}

func TestHelpersWireContracts(t *testing.T) {
	t.Run("LoadInjectedConfig", func(t *testing.T) {
		cases := []struct {
			name    string
			envVal  string
			wantKey string
			wantVal any
			wantLen int
		}{
			{"empty env", "", "", nil, 0},
			{"valid object", `{"apiKey":"abc","retries":3}`, "apiKey", "abc", 2},
			{"malformed json", `{not-json`, "", nil, 0},
			{"json array ignored", `[1,2,3]`, "", nil, 0},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				t.Setenv("YCP_CONFIG_JSON", tc.envVal)
				cfg := LoadInjectedConfig()
				if len(cfg) != tc.wantLen {
					t.Fatalf("len(LoadInjectedConfig()) = %d, want %d (%v)", len(cfg), tc.wantLen, cfg)
				}
				if tc.wantKey != "" && cfg[tc.wantKey] != tc.wantVal {
					t.Fatalf("cfg[%q] = %v, want %v", tc.wantKey, cfg[tc.wantKey], tc.wantVal)
				}
			})
		}
	})

	t.Run("DiscoverGatewayURL", func(t *testing.T) {
		tmp := t.TempDir()
		if err := os.WriteFile(
			filepath.Join(tmp, "connector-gateway.json"),
			[]byte(`{"url":"ws://127.0.0.1:29999/ycp/v1"}`),
			0o600,
		); err != nil {
			t.Fatalf("write discovery file: %v", err)
		}
		t.Setenv("YCP_GATEWAY_URL", "")
		t.Setenv("YI_CONSOLE_HOME", tmp)
		if got := DiscoverGatewayURL(); got != "ws://127.0.0.1:29999/ycp/v1" {
			t.Fatalf("DiscoverGatewayURL() from file = %q", got)
		}

		t.Setenv("YCP_GATEWAY_URL", "ws://127.0.0.1:19888/ycp/v1")
		if got := DiscoverGatewayURL(); got != "ws://127.0.0.1:19888/ycp/v1" {
			t.Fatalf("DiscoverGatewayURL() from env = %q", got)
		}
	})

	t.Run("RPC helpers", func(t *testing.T) {
		d := newMockStdioDaemon(t)
		kvStore := map[string]string{}
		var kvMu sync.Mutex

		var statusCalls []map[string]any
		var statusMu sync.Mutex
		d.onRequest("status/report", func(params map[string]any) (any, error) {
			statusMu.Lock()
			statusCalls = append(statusCalls, params)
			statusMu.Unlock()
			return map[string]any{"ok": true}, nil
		})
		d.onRequest("kv/set", func(params map[string]any) (any, error) {
			kvMu.Lock()
			kvStore[params["key"].(string)] = params["value"].(string)
			kvMu.Unlock()
			return map[string]any{"ok": true}, nil
		})
		d.onRequest("kv/get", func(params map[string]any) (any, error) {
			kvMu.Lock()
			v, ok := kvStore[params["key"].(string)]
			kvMu.Unlock()
			if !ok {
				return map[string]any{"value": nil}, nil
			}
			return map[string]any{"value": v}, nil
		})
		d.onRequest("kv/delete", func(params map[string]any) (any, error) {
			kvMu.Lock()
			delete(kvStore, params["key"].(string))
			kvMu.Unlock()
			return map[string]any{"ok": true}, nil
		})
		d.onRequest("outbox/pull", func(params map[string]any) (any, error) {
			return map[string]any{
				"items": []map[string]any{{"outboxId": "ob_pull_1", "botId": params["botId"]}},
			}, nil
		})
		d.onRequest("outbox/extend", func(params map[string]any) (any, error) {
			return map[string]any{"leaseExpiresAt": int64(1700000120000)}, nil
		})
		d.onRequest("stream/abort", func(params map[string]any) (any, error) {
			return map[string]any{"status": "aborted"}, nil
		})

		c := New("go-helpers", "1.0.0", nil, "ycp_v1_help.secret")
		cancel, done := startSession(t, c, d)
		defer func() {
			cancel()
			<-done
		}()

		ctx, callCancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer callCancel()

		// ReportStatus: nil metrics omitted vs non-nil metrics included
		if err := c.ReportStatus(ctx, "ok", "all good", nil); err != nil {
			t.Fatalf("ReportStatus(nil): %v", err)
		}
		if err := c.ReportStatus(ctx, "degraded", "high lag", map[string]any{"lagMs": 250}); err != nil {
			t.Fatalf("ReportStatus(metrics): %v", err)
		}
		statusMu.Lock()
		if len(statusCalls) != 2 {
			t.Fatalf("expected 2 status calls, got %d", len(statusCalls))
		}
		if _, hasMetrics := statusCalls[0]["metrics"]; hasMetrics {
			t.Fatalf("ReportStatus(nil) must omit metrics key, got %+v", statusCalls[0])
		}
		if m, ok := statusCalls[1]["metrics"].(map[string]any); !ok || m["lagMs"] != float64(250) {
			t.Fatalf("ReportStatus(metrics) got %+v", statusCalls[1])
		}
		statusMu.Unlock()

		// KvSet / KvGet / KvDelete
		if _, ok, err := c.KvGet(ctx, "missing"); err != nil || ok {
			t.Fatalf("KvGet(missing) = (%v, %v), want (false, nil)", ok, err)
		}
		if err := c.KvSet(ctx, "cursor", "v42"); err != nil {
			t.Fatalf("KvSet: %v", err)
		}
		if val, ok, err := c.KvGet(ctx, "cursor"); err != nil || !ok || val != "v42" {
			t.Fatalf("KvGet(cursor) = (%q, %v, %v), want (\"v42\", true, nil)", val, ok, err)
		}
		if err := c.KvDelete(ctx, "cursor"); err != nil {
			t.Fatalf("KvDelete: %v", err)
		}
		if _, ok, err := c.KvGet(ctx, "cursor"); err != nil || ok {
			t.Fatalf("KvGet after delete = (%v, %v), want (false, nil)", ok, err)
		}

		// OutboxPull / OutboxExtend / OutboxAck / OutboxNack
		items, err := c.OutboxPull(ctx, "bot_1", 10)
		if err != nil || len(items) != 1 || items[0]["outboxId"] != "ob_pull_1" {
			t.Fatalf("OutboxPull = (%+v, %v)", items, err)
		}
		pullFrame, err := d.waitForFrame(func(f testRPCFrame) bool { return f.Method == "outbox/pull" }, time.Second)
		if err != nil || pullFrame.Params["botId"] != "bot_1" || pullFrame.Params["limit"] != float64(10) {
			t.Fatalf("outbox/pull params = %+v, err=%v", pullFrame.Params, err)
		}

		exp, err := c.OutboxExtend(ctx, "ob_pull_1", "lt_9", 90)
		if err != nil || exp != 1700000120000 {
			t.Fatalf("OutboxExtend = (%d, %v)", exp, err)
		}
		extFrame, err := d.waitForFrame(func(f testRPCFrame) bool { return f.Method == "outbox/extend" }, time.Second)
		if err != nil || extFrame.Params["leaseSec"] != float64(90) {
			t.Fatalf("outbox/extend params = %+v, err=%v", extFrame.Params, err)
		}

		if err := c.OutboxAck(ctx, "ob_pull_1", "lt_9"); err != nil {
			t.Fatalf("OutboxAck: %v", err)
		}
		if err := c.OutboxNack(ctx, "ob_pull_2", "lt_10", "gone", "deleted", 0); err != nil {
			t.Fatalf("OutboxNack: %v", err)
		}

		// AbortStream
		abortRaw, err := c.AbortStream(ctx, "bot_1", "st_77", "owner pressed stop")
		if err != nil {
			t.Fatalf("AbortStream: %v", err)
		}
		var abortRes map[string]any
		if err := json.Unmarshal(abortRaw, &abortRes); err != nil || abortRes["status"] != "aborted" {
			t.Fatalf("AbortStream result = %s, err=%v", string(abortRaw), err)
		}
		abortFrame, err := d.waitForFrame(func(f testRPCFrame) bool { return f.Method == "stream/abort" }, time.Second)
		if err != nil {
			t.Fatalf("missing stream/abort frame: %v", err)
		}
		if abortFrame.Params["botId"] != "bot_1" || abortFrame.Params["streamId"] != "st_77" || abortFrame.Params["reason"] != "owner pressed stop" {
			t.Fatalf("stream/abort params = %+v", abortFrame.Params)
		}
		actor, _ := abortFrame.Params["actor"].(map[string]any)
		if actor["id"] != "conn_go_1" || actor["role"] != "owner" {
			t.Fatalf("stream/abort default actor = %+v", actor)
		}
	})
}

func TestRunStdioCancellationNoGoroutineLeak(t *testing.T) {
	// Warm up runtime and capture baseline goroutine count.
	runtime.GC()
	baseGoroutines := runtime.NumGoroutine()

	const cycles = 5
	for i := 0; i < cycles; i++ {
		d := newMockStdioDaemon(t)
		c := New(fmt.Sprintf("go-leak-%d", i), "1.0.0", nil, "ycp_v1_leak.secret")
		cancel, done := startSession(t, c, d)

		// Cancel while scanner goroutine is blocked reading from the open io.PipeReader.
		cancel()
		select {
		case err := <-done:
			if !errors.Is(err, context.Canceled) {
				t.Fatalf("cycle %d: RunStdio returned %v, want context.Canceled", i, err)
			}
		case <-time.After(2 * time.Second):
			t.Fatalf("cycle %d: RunStdio hung on cancellation", i)
		}
		d.Close()
	}

	deadline := time.Now().Add(1 * time.Second)
	for {
		runtime.Gosched()
		cur := runtime.NumGoroutine()
		if cur <= baseGoroutines+1 {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("goroutine leak detected after %d RunStdio cycles: baseline=%d, current=%d", cycles, baseGoroutines, cur)
		}
		time.Sleep(10 * time.Millisecond)
	}
}
