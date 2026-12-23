// Package ycp provides a zero-dependency Go SDK for the Yi Connector Protocol (YCP v1.0),
// supporting Managed Stdio transport and pluggable WebSocket transports.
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
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

const ProtocolVersion = "1.0"

// McpServerRef declares a standard MCP server exposed by this connector.
// YCP never bridges tool calls; yi-agentd talks directly to this MCP endpoint with progressive disclosure.
type McpServerRef struct {
	Name        string            `json:"name"`
	Description string            `json:"description,omitempty"`
	Transport   string            `json:"transport"` // http | stdio
	URL         string            `json:"url,omitempty"`
	Headers     map[string]string `json:"headers,omitempty"`
	Command     string            `json:"command,omitempty"`
	Args        []string          `json:"args,omitempty"`
	Cwd         string            `json:"cwd,omitempty"`
	Env         map[string]string `json:"env,omitempty"`
	Mount       string            `json:"mount,omitempty"`       // bot_and_tasks | bot_only | tasks_only
	RiskDefault string            `json:"riskDefault,omitempty"` // read | write | destructive
	Source      string            `json:"source,omitempty"`      // builtin | external | native
}

// OutboxHandler processes a daemon-delivered OutboxEnvelope and returns an optional externalMessageId.
type OutboxHandler func(ctx context.Context, env map[string]any) (externalMessageID string, err error)

// DiscoverGatewayURL resolves the local YCP WebSocket URL from env or ~/.yi-console/connector-gateway.json.
func DiscoverGatewayURL() string {
	if v := os.Getenv("YCP_GATEWAY_URL"); v != "" {
		return v
	}
	base := os.Getenv("YI_CONSOLE_HOME")
	if base == "" {
		if h, err := os.UserHomeDir(); err == nil && h != "" {
			base = filepath.Join(h, ".yi-console")
		}
	}
	if base != "" {
		if b, err := os.ReadFile(filepath.Join(base, "connector-gateway.json")); err == nil {
			var m map[string]any
			if json.Unmarshal(b, &m) == nil {
				if u, ok := m["url"].(string); ok && u != "" {
					return u
				}
			}
		}
	}
	return "ws://127.0.0.1:19800/ycp/v1"
}

// Connector is a bidirectional YCP v1.0 JSON-RPC 2.0 client.
type Connector struct {
	Name         string
	Version      string
	Capabilities []string
	PromptHint   string
	Token        string

	ConnectorID string
	SessionID   string
	Bindings    []map[string]any

	OnOutbox OutboxHandler

	stateMu    sync.RWMutex
	mcpServers []McpServerRef
	heartbeat  time.Duration
	nextID     atomic.Uint64
	pendingMu  sync.Mutex
	pending    map[uint64]chan rpcResult
	writeMu    sync.Mutex
	writeLine  func(string) error
}

type rpcResult struct {
	val json.RawMessage
	err error
}

// New creates a YCP connector client initialized with YCP_TOKEN from the environment when token is empty.
func New(name, version string, capabilities []string, token string) *Connector {
	if token == "" {
		token = os.Getenv("YCP_TOKEN")
	}
	if len(capabilities) == 0 {
		capabilities = []string{"inbox", "outbox"}
	}
	return &Connector{
		Name:         name,
		Version:      version,
		Capabilities: capabilities,
		Token:        token,
		ConnectorID:  os.Getenv("YCP_CONNECTOR_ID"),
		heartbeat:    30 * time.Second,
		pending:      make(map[uint64]chan rpcResult),
	}
}

// ExposeMcpServer declares a standard MCP server (http / stdio) to expose to bound Bots.
func (c *Connector) ExposeMcpServer(ref McpServerRef) {
	if ref.Transport == "" {
		ref.Transport = "http"
	}
	if ref.Mount == "" {
		ref.Mount = "bot_and_tasks"
	}
	c.stateMu.Lock()
	defer c.stateMu.Unlock()
	c.mcpServers = append(c.mcpServers, ref)
	hasMcp := false
	for _, cap := range c.Capabilities {
		if cap == "mcp" {
			hasMcp = true
			break
		}
	}
	if !hasMcp {
		c.Capabilities = append(c.Capabilities, "mcp")
	}
}

// HeartbeatInterval returns the server-negotiated heartbeat interval (defaulting to 30s).
func (c *Connector) HeartbeatInterval() time.Duration {
	c.stateMu.RLock()
	hb := c.heartbeat
	c.stateMu.RUnlock()
	if hb <= 0 {
		return 30 * time.Second
	}
	return hb
}

// GetBindings returns a thread-safe snapshot of the connector's current Bot bindings.
func (c *Connector) GetBindings() []map[string]any {
	c.stateMu.RLock()
	defer c.stateMu.RUnlock()
	if len(c.Bindings) == 0 {
		return nil
	}
	out := make([]map[string]any, len(c.Bindings))
	copy(out, c.Bindings)
	return out
}

func (c *Connector) sendRaw(line string) error {
	c.writeMu.Lock()
	defer c.writeMu.Unlock()
	if c.writeLine == nil {
		return errors.New("connector is not connected")
	}
	return c.writeLine(line)
}

func (c *Connector) failPending(err error) {
	if err == nil {
		err = io.EOF
	}
	c.pendingMu.Lock()
	pending := c.pending
	c.pending = make(map[uint64]chan rpcResult)
	c.pendingMu.Unlock()
	for _, ch := range pending {
		select {
		case ch <- rpcResult{err: err}:
		default:
		}
	}
}

// NotifyMcpChanged pushes notifications/mcp/list_changed for zero-restart hot reload.
func (c *Connector) NotifyMcpChanged() error {
	c.stateMu.RLock()
	servers := make([]McpServerRef, len(c.mcpServers))
	copy(servers, c.mcpServers)
	c.stateMu.RUnlock()

	b, err := json.Marshal(map[string]any{
		"jsonrpc": "2.0",
		"method":  "notifications/mcp/list_changed",
		"params":  map[string]any{"mcpServers": servers},
	})
	if err != nil {
		return err
	}
	return c.sendRaw(string(b))
}

// Call invokes a YCP method on the daemon and waits for its result.
func (c *Connector) Call(ctx context.Context, method string, params any) (json.RawMessage, error) {
	id := c.nextID.Add(1)
	ch := make(chan rpcResult, 1)
	c.pendingMu.Lock()
	c.pending[id] = ch
	c.pendingMu.Unlock()
	defer func() {
		c.pendingMu.Lock()
		delete(c.pending, id)
		c.pendingMu.Unlock()
	}()

	var rawParams json.RawMessage
	if params == nil {
		rawParams = json.RawMessage("{}")
	} else {
		b, err := json.Marshal(params)
		if err != nil {
			return nil, err
		}
		if len(b) == 0 || strings.TrimSpace(string(b)) == "null" {
			rawParams = json.RawMessage("{}")
		} else {
			rawParams = json.RawMessage(b)
		}
	}
	frame, err := json.Marshal(map[string]any{
		"jsonrpc": "2.0",
		"id":      id,
		"method":  method,
		"params":  rawParams,
	})
	if err != nil {
		return nil, err
	}
	if err := c.sendRaw(string(frame)); err != nil {
		return nil, err
	}
	select {
	case <-ctx.Done():
		return nil, ctx.Err()
	case res := <-ch:
		return res.val, res.err
	}
}

// PushEvents submits a batch of CloudEvents-aligned InboxEvent objects to the daemon.
func (c *Connector) PushEvents(ctx context.Context, events []map[string]any) (json.RawMessage, error) {
	return c.Call(ctx, "inbox/push", map[string]any{"events": events})
}

// ResolveInteraction resolves a pending Bot confirmation interaction on behalf of an authorized owner.
func (c *Connector) ResolveInteraction(ctx context.Context, params map[string]any) (json.RawMessage, error) {
	return c.Call(ctx, "interactions/resolve", params)
}

// RunStdio drives the connector over newline-delimited JSON-RPC 2.0 on stdin/stdout (Managed Stdio mode).
func (c *Connector) RunStdio(ctx context.Context, r io.Reader, w io.Writer) error {
	c.writeMu.Lock()
	c.writeLine = func(s string) error {
		_, err := io.WriteString(w, s+"\n")
		return err
	}
	c.writeMu.Unlock()
	defer func() {
		c.writeMu.Lock()
		c.writeLine = nil
		c.writeMu.Unlock()
		c.failPending(io.EOF)
	}()

	readCtx, cancelRead := context.WithCancel(ctx)
	defer cancelRead()

	errCh := make(chan error, 1)
	go func() {
		var readErr error
		defer func() {
			failErr := readErr
			if failErr == nil {
				failErr = io.EOF
			}
			c.failPending(failErr)
			cancelRead()
			errCh <- readErr
		}()
		sc := bufio.NewScanner(r)
		sc.Buffer(make([]byte, 64*1024), 8*1024*1024)
		for sc.Scan() {
			line := sc.Text()
			if line != "" {
				c.dispatchFrame(readCtx, line)
			}
		}
		readErr = sc.Err()
	}()

	if err := c.handshake(readCtx); err != nil {
		return err
	}
	ticker := time.NewTicker(c.HeartbeatInterval())
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return ctx.Err()
		case err := <-errCh:
			return err
		case <-ticker.C:
			pctx, cancel := context.WithTimeout(readCtx, 10*time.Second)
			_, err := c.Call(pctx, "ping", map[string]any{})
			cancel()
			if err != nil {
				cancelRead()
				c.failPending(err)
				return fmt.Errorf("heartbeat ping failed: %w", err)
			}
		}
	}
}

func (c *Connector) handshake(ctx context.Context) error {
	c.stateMu.RLock()
	servers := make([]McpServerRef, len(c.mcpServers))
	copy(servers, c.mcpServers)
	caps := make([]string, len(c.Capabilities))
	copy(caps, c.Capabilities)
	c.stateMu.RUnlock()

	params := map[string]any{
		"protocolVersion": ProtocolVersion,
		"token":           c.Token,
		"clientInfo":      map[string]any{"name": c.Name, "version": c.Version, "language": "go"},
		"capabilities":    caps,
		"mcpServers":      servers,
	}
	if c.PromptHint != "" {
		params["promptHint"] = c.PromptHint
	}
	initCtx, cancel := context.WithTimeout(ctx, 15*time.Second)
	defer cancel()
	raw, err := c.Call(initCtx, "initialize", params)
	if err != nil {
		return err
	}
	var res struct {
		ConnectorID string           `json:"connectorId"`
		SessionID   string           `json:"sessionId"`
		Bindings    []map[string]any `json:"bindings"`
		HeartbeatMs int64            `json:"heartbeatMs"`
	}
	if err := json.Unmarshal(raw, &res); err != nil {
		return err
	}
	hb := 30 * time.Second
	if res.HeartbeatMs > 0 {
		hb = time.Duration(res.HeartbeatMs) * time.Millisecond
	}
	if hb < 5*time.Second {
		hb = 5 * time.Second
	}
	c.stateMu.Lock()
	c.ConnectorID = res.ConnectorID
	c.SessionID = res.SessionID
	c.Bindings = res.Bindings
	c.heartbeat = hb
	c.stateMu.Unlock()
	return c.sendRaw(`{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}`)
}

func (c *Connector) dispatchFrame(ctx context.Context, raw string) {
	var env struct {
		ID     json.RawMessage `json:"id"`
		Method string          `json:"method"`
		Params json.RawMessage `json:"params"`
		Result json.RawMessage `json:"result"`
		Error  *struct {
			Code    int    `json:"code"`
			Message string `json:"message"`
		} `json:"error"`
	}
	if err := json.Unmarshal([]byte(raw), &env); err != nil {
		return
	}
	// Responses have no "method"; never route them as requests or notifications even when "id" is null.
	if env.Method == "" {
		if len(env.ID) > 0 {
			var id uint64
			if json.Unmarshal(env.ID, &id) == nil {
				c.pendingMu.Lock()
				ch := c.pending[id]
				delete(c.pending, id)
				c.pendingMu.Unlock()
				if ch != nil {
					var resp rpcResult
					if env.Error != nil {
						resp = rpcResult{err: fmt.Errorf("YCP error %d: %s", env.Error.Code, env.Error.Message)}
					} else {
						resp = rpcResult{val: env.Result}
					}
					select {
					case ch <- resp:
					default:
					}
				}
			}
		}
		return
	}
	idTrimmed := strings.TrimSpace(string(env.ID))
	isNotification := len(idTrimmed) == 0 || idTrimmed == "null"

	var params map[string]any
	paramsTrimmed := strings.TrimSpace(string(env.Params))
	if len(paramsTrimmed) == 0 {
		params = map[string]any{}
	} else {
		if paramsTrimmed[0] != '{' {
			if !isNotification {
				c.sendErr(env.ID, -32602, "Invalid params: expected JSON object")
			}
			return
		}
		if err := json.Unmarshal(env.Params, &params); err != nil || params == nil {
			if !isNotification {
				c.sendErr(env.ID, -32602, "Invalid params: expected JSON object")
			}
			return
		}
	}

	if isNotification {
		switch env.Method {
		case "notifications/outbox/deliver":
			go c.handleOutbox(ctx, params)
		case "notifications/bindings/updated":
			if rawB, err := json.Marshal(params["bindings"]); err == nil {
				var b []map[string]any
				if json.Unmarshal(rawB, &b) == nil {
					c.stateMu.Lock()
					c.Bindings = b
					c.stateMu.Unlock()
				}
			}
		}
		return
	}
	c.sendErr(env.ID, -32601, "Method not found: "+env.Method)
}

func (c *Connector) handleOutbox(ctx context.Context, env map[string]any) {
	const outboxRPCTimeout = 15 * time.Second
	obID, _ := env["outboxId"].(string)
	lease, _ := env["leaseToken"].(string)
	delivered := false
	defer func() {
		if r := recover(); r != nil {
			fmt.Fprintf(os.Stderr, "[%s] outbox handler panic for %s: %v\n", c.Name, obID, r)
			if !delivered {
				nackCtx, cancel := context.WithTimeout(ctx, outboxRPCTimeout)
				defer cancel()
				if _, err := c.Call(nackCtx, "outbox/nack", map[string]any{
					"outboxId":    obID,
					"leaseToken":  lease,
					"disposition": "retryable",
					"error":       fmt.Sprintf("outbox handler panic: %v", r),
				}); err != nil {
					fmt.Fprintf(os.Stderr, "[%s] outbox/nack failed after panic for %s: %v\n", c.Name, obID, err)
				}
			}
		}
	}()

	if c.OnOutbox == nil {
		nackCtx, cancel := context.WithTimeout(ctx, outboxRPCTimeout)
		defer cancel()
		if _, err := c.Call(nackCtx, "outbox/nack", map[string]any{
			"outboxId":    obID,
			"leaseToken":  lease,
			"disposition": "permanent",
			"error":       "No outbox handler",
		}); err != nil {
			fmt.Fprintf(os.Stderr, "[%s] outbox/nack failed for %s: %v\n", c.Name, obID, err)
		}
		return
	}
	extID, err := c.OnOutbox(ctx, env)
	if err != nil {
		nackCtx, cancel := context.WithTimeout(ctx, outboxRPCTimeout)
		defer cancel()
		if _, nackErr := c.Call(nackCtx, "outbox/nack", map[string]any{
			"outboxId":    obID,
			"leaseToken":  lease,
			"disposition": "retryable",
			"error":       err.Error(),
		}); nackErr != nil {
			fmt.Fprintf(os.Stderr, "[%s] outbox/nack failed for %s: %v\n", c.Name, obID, nackErr)
		}
		return
	}
	delivered = true
	p := map[string]any{"outboxId": obID, "leaseToken": lease}
	if extID != "" {
		p["externalMessageId"] = extID
	}
	ackCtx, cancel := context.WithTimeout(ctx, outboxRPCTimeout)
	defer cancel()
	if _, ackErr := c.Call(ackCtx, "outbox/ack", p); ackErr != nil {
		fmt.Fprintf(os.Stderr, "[%s] warning: outbox/ack failed after delivery for %s: %v\n", c.Name, obID, ackErr)
	}
}

func (c *Connector) sendOK(id json.RawMessage, result any) {
	b, err := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": id, "result": result})
	if err != nil {
		return
	}
	_ = c.sendRaw(string(b))
}

func (c *Connector) sendErr(id json.RawMessage, code int, msg string) {
	b, err := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": id, "error": map[string]any{"code": code, "message": msg}})
	if err != nil {
		return
	}
	_ = c.sendRaw(string(b))
}
