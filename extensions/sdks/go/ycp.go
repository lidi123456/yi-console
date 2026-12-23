// Package ycp provides a zero-dependency Go SDK for the Yi Connector Protocol (YCP v1.0).
//
// It implements the Managed Stdio transport (newline-delimited JSON-RPC 2.0 over stdin/stdout)
// via Connector.RunStdio, along with loopback gateway URL discovery (DiscoverGatewayURL)
// and injected configuration loading (LoadInjectedConfig).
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

const (
	ProtocolVersion       = "1.0"
	maxConcurrentHandlers = 32
	outboxRPCTimeout      = 15 * time.Second
	drainOutboxRPCTimeout = 5 * time.Second
)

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

// Binding represents an authorized Bot binding returned by initialize and notifications/bindings/updated.
type Binding struct {
	BindingID string         `json:"bindingId"`
	BotID     string         `json:"botId"`
	BotName   string         `json:"botName"`
	Enabled   bool           `json:"enabled"`
	Scopes    []string       `json:"scopes,omitempty"`
	Meta      map[string]any `json:"meta,omitempty"`
}

// OutboxError is a typed outbox delivery error specifying YCP outbox/nack disposition
// ("retryable", "permanent", or "gone") and an optional retry backoff in seconds.
type OutboxError struct {
	Disposition   string
	RetryAfterSec int
	Message       string
}

// Error implements the error interface for both OutboxError values and pointers.
func (e OutboxError) Error() string {
	if e.Message != "" {
		return e.Message
	}
	if e.Disposition != "" {
		return "outbox delivery failed (" + e.Disposition + ")"
	}
	return "outbox delivery failed"
}

// OutboxHandler processes a daemon-delivered OutboxEnvelope and returns an optional externalMessageId.
type OutboxHandler func(ctx context.Context, env map[string]any) (externalMessageID string, err error)

// ContextHandler serves daemon-initiated context/read requests.
type ContextHandler func(ctx context.Context, params map[string]any) (map[string]any, error)

// MediaHandler serves daemon-initiated media/fetch requests.
type MediaHandler func(ctx context.Context, params map[string]any) (map[string]any, error)

// DiscoverGatewayURL resolves the local YCP WebSocket URL from env or ~/.yi-console/connector-gateway.json.
func DiscoverGatewayURL() string {
	if v := strings.TrimSpace(os.Getenv("YCP_GATEWAY_URL")); v != "" {
		return v
	}
	base := strings.TrimSpace(os.Getenv("YI_CONSOLE_HOME"))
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

// LoadInjectedConfig parses the JSON object injected via YCP_CONFIG_JSON.
// Returns an empty map when the environment variable is unset or malformed.
func LoadInjectedConfig() map[string]any {
	raw := strings.TrimSpace(os.Getenv("YCP_CONFIG_JSON"))
	if raw == "" {
		return map[string]any{}
	}
	var parsed map[string]any
	if err := json.Unmarshal([]byte(raw), &parsed); err != nil || parsed == nil {
		return map[string]any{}
	}
	return parsed
}

// Connector is a bidirectional YCP v1.0 JSON-RPC 2.0 client over Managed Stdio.
type Connector struct {
	Name         string
	Version      string
	Capabilities []string
	PromptHint   string
	Token        string

	OnOutbox          OutboxHandler
	OnContext         ContextHandler
	OnMedia           MediaHandler
	OnBindingsUpdated func(bindings []Binding)

	stateMu     sync.RWMutex
	connectorID string
	sessionID   string
	bindings    []Binding
	mcpServers  []McpServerRef
	heartbeat   time.Duration

	nextID    atomic.Uint64
	pendingMu sync.Mutex
	pending   map[uint64]chan rpcResult
	closed    bool
	closeErr  error

	writeMu   sync.Mutex
	writeLine func(string) error

	handlerMu sync.Mutex
	stopping  bool
	handlerWG sync.WaitGroup
}

type rpcResult struct {
	val json.RawMessage
	err error
}

// New creates a YCP connector client initialized with YCP_TOKEN from the environment when token is empty.
func New(name, version string, capabilities []string, token string) *Connector {
	if token == "" {
		token = strings.TrimSpace(os.Getenv("YCP_TOKEN"))
	}
	caps := normalizeCapabilities(capabilities)
	return &Connector{
		Name:         name,
		Version:      version,
		Capabilities: caps,
		Token:        token,
		connectorID:  os.Getenv("YCP_CONNECTOR_ID"),
		heartbeat:    30 * time.Second,
		pending:      make(map[uint64]chan rpcResult),
	}
}

func normalizeCapabilities(raw []string) []string {
	if len(raw) == 0 {
		return []string{"inbox", "outbox"}
	}
	out := make([]string, 0, len(raw))
	seen := make(map[string]struct{}, len(raw))
	for _, cap := range raw {
		switch cap {
		case "context.read":
			cap = "resources.context"
		case "media.fetch":
			cap = "resources.media"
		}
		if _, ok := seen[cap]; !ok {
			seen[cap] = struct{}{}
			out = append(out, cap)
		}
	}
	return out
}

func normalizeDisposition(disp string) string {
	switch strings.TrimSpace(strings.ToLower(disp)) {
	case "permanent":
		return "permanent"
	case "gone":
		return "gone"
	default:
		return "retryable"
	}
}

func cloneAnyValue(v any) any {
	switch typed := v.(type) {
	case map[string]any:
		return cloneAnyMap(typed)
	case []any:
		cp := make([]any, len(typed))
		for i, item := range typed {
			cp[i] = cloneAnyValue(item)
		}
		return cp
	default:
		return v
	}
}

func cloneAnyMap(m map[string]any) map[string]any {
	if m == nil {
		return nil
	}
	cp := make(map[string]any, len(m))
	for k, v := range m {
		cp[k] = cloneAnyValue(v)
	}
	return cp
}

func cloneBinding(b Binding) Binding {
	cp := b
	if b.Scopes != nil {
		cp.Scopes = append([]string(nil), b.Scopes...)
	}
	cp.Meta = cloneAnyMap(b.Meta)
	return cp
}

func cloneBindings(src []Binding) []Binding {
	if len(src) == 0 {
		return nil
	}
	out := make([]Binding, len(src))
	for i, b := range src {
		out[i] = cloneBinding(b)
	}
	return out
}

// ConnectorID returns the server-assigned (or YCP_CONNECTOR_ID env) connector identifier safely across goroutines.
func (c *Connector) ConnectorID() string {
	c.stateMu.RLock()
	id := c.connectorID
	c.stateMu.RUnlock()
	return id
}

// SessionID returns the server-assigned session identifier safely across goroutines.
func (c *Connector) SessionID() string {
	c.stateMu.RLock()
	id := c.sessionID
	c.stateMu.RUnlock()
	return id
}

// Bindings returns a thread-safe deep copy of the connector's current Bot bindings.
func (c *Connector) Bindings() []Binding {
	c.stateMu.RLock()
	out := cloneBindings(c.bindings)
	c.stateMu.RUnlock()
	return out
}

// GetBindings is an alias for Bindings returning a thread-safe snapshot of current Bot bindings.
func (c *Connector) GetBindings() []Binding {
	return c.Bindings()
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

func (c *Connector) sendRaw(line string) error {
	c.writeMu.Lock()
	defer c.writeMu.Unlock()
	if c.writeLine == nil {
		return errors.New("connector is not connected")
	}
	return c.writeLine(line)
}

func (c *Connector) closePending(err error) {
	if err == nil {
		err = io.EOF
	}
	c.pendingMu.Lock()
	c.closed = true
	if c.closeErr == nil {
		c.closeErr = err
	}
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

func (c *Connector) resetSessionState() {
	c.pendingMu.Lock()
	c.closed = false
	c.closeErr = nil
	c.pending = make(map[uint64]chan rpcResult)
	c.pendingMu.Unlock()

	c.handlerMu.Lock()
	c.stopping = false
	c.handlerMu.Unlock()
}

func (c *Connector) setStopping() {
	c.handlerMu.Lock()
	c.stopping = true
	c.handlerMu.Unlock()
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
	if c.closed {
		err := c.closeErr
		c.pendingMu.Unlock()
		if err == nil {
			err = io.EOF
		}
		return nil, err
	}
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

// ReportStatus reports connector health state ("ok", "degraded", or "error") and optional detail/metrics.
// When metrics is nil, the "metrics" field is omitted so persisted daemon metrics are preserved.
func (c *Connector) ReportStatus(ctx context.Context, state, detail string, metrics map[string]any) error {
	if state == "" || state == "healthy" {
		state = "ok"
	}
	params := map[string]any{
		"state":  state,
		"detail": detail,
	}
	if metrics != nil {
		params["metrics"] = metrics
	}
	_, err := c.Call(ctx, "status/report", params)
	return err
}

// KvGet reads a persisted connector-scoped state key.
// Returns (value, true, nil) when found, or ("", false, nil) when the key is unset.
func (c *Connector) KvGet(ctx context.Context, key string) (string, bool, error) {
	raw, err := c.Call(ctx, "kv/get", map[string]any{"key": key})
	if err != nil {
		return "", false, err
	}
	var res struct {
		Value *string `json:"value"`
	}
	if err := json.Unmarshal(raw, &res); err != nil {
		return "", false, err
	}
	if res.Value == nil {
		return "", false, nil
	}
	return *res.Value, true, nil
}

// KvSet writes a persisted connector-scoped state key.
func (c *Connector) KvSet(ctx context.Context, key, val string) error {
	_, err := c.Call(ctx, "kv/set", map[string]any{"key": key, "value": val})
	return err
}

// KvDelete deletes a persisted connector-scoped state key.
func (c *Connector) KvDelete(ctx context.Context, key string) error {
	_, err := c.Call(ctx, "kv/delete", map[string]any{"key": key})
	return err
}

// OutboxPull pulls and leases pending outbox envelopes (optionally filtered by botID).
func (c *Connector) OutboxPull(ctx context.Context, botID string, limit int) ([]map[string]any, error) {
	params := map[string]any{}
	if botID != "" {
		params["botId"] = botID
	}
	if limit > 0 {
		params["limit"] = limit
	}
	raw, err := c.Call(ctx, "outbox/pull", params)
	if err != nil {
		return nil, err
	}
	var res struct {
		Items []map[string]any `json:"items"`
	}
	if err := json.Unmarshal(raw, &res); err != nil {
		return nil, err
	}
	return res.Items, nil
}

// OutboxAck acknowledges successful delivery of a leased outbox item.
// An optional externalMessageID may be supplied as the fourth argument.
func (c *Connector) OutboxAck(ctx context.Context, id, leaseToken string, externalMessageID ...string) error {
	params := map[string]any{
		"outboxId":   id,
		"leaseToken": leaseToken,
	}
	if len(externalMessageID) > 0 && externalMessageID[0] != "" {
		params["externalMessageId"] = externalMessageID[0]
	}
	_, err := c.Call(ctx, "outbox/ack", params)
	return err
}

// OutboxNack reports delivery failure with an explicit disposition ("retryable", "permanent", or "gone")
// and an optional retryAfterSec backoff (omitted when <= 0).
func (c *Connector) OutboxNack(ctx context.Context, id, leaseToken, disp, errMsg string, retryAfterSec int) error {
	if strings.TrimSpace(errMsg) == "" {
		errMsg = "Delivery failed"
	}
	params := map[string]any{
		"outboxId":    id,
		"leaseToken":  leaseToken,
		"disposition": normalizeDisposition(disp),
		"error":       errMsg,
	}
	if retryAfterSec > 0 {
		params["retryAfterSec"] = retryAfterSec
	}
	_, err := c.Call(ctx, "outbox/nack", params)
	return err
}

// OutboxExtend extends an active outbox lease and returns the updated leaseExpiresAt timestamp in milliseconds.
func (c *Connector) OutboxExtend(ctx context.Context, id, leaseToken string, extendSec int) (int64, error) {
	if extendSec <= 0 {
		extendSec = 60
	}
	raw, err := c.Call(ctx, "outbox/extend", map[string]any{
		"outboxId":   id,
		"leaseToken": leaseToken,
		"leaseSec":   extendSec,
	})
	if err != nil {
		return 0, err
	}
	var res struct {
		LeaseExpiresAt int64 `json:"leaseExpiresAt"`
	}
	if err := json.Unmarshal(raw, &res); err != nil {
		return 0, err
	}
	return res.LeaseExpiresAt, nil
}

// AbortStream requests cancellation of an active streaming turn on the daemon.
// An optional actor map (matching YCP Sender) may be passed as the fifth argument; otherwise a default
// owner actor derived from the connector identity is included.
func (c *Connector) AbortStream(ctx context.Context, botID, streamID, reason string, actor ...map[string]any) (json.RawMessage, error) {
	var actorObj map[string]any
	if len(actor) > 0 && actor[0] != nil {
		actorObj = actor[0]
	} else {
		actorID := c.ConnectorID()
		if actorID == "" {
			actorID = c.Name
		}
		actorObj = map[string]any{"id": actorID, "role": "owner"}
	}
	params := map[string]any{
		"botId":    botID,
		"streamId": streamID,
		"actor":    actorObj,
	}
	if reason != "" {
		params["reason"] = reason
	}
	return c.Call(ctx, "stream/abort", params)
}

// RunStdio drives the connector over newline-delimited JSON-RPC 2.0 on stdin/stdout (Managed Stdio mode).
//
// If r implements io.Closer (such as *os.File or *io.PipeReader), RunStdio closes r on cancellation or exit
// so the background scanner goroutine terminates without leaking. In-flight outbox and request handlers are
// tracked via sync.WaitGroup and drained before RunStdio returns.
func (c *Connector) RunStdio(ctx context.Context, r io.Reader, w io.Writer) error {
	c.resetSessionState()
	c.writeMu.Lock()
	c.writeLine = func(s string) error {
		_, err := io.WriteString(w, s+"\n")
		return err
	}
	c.writeMu.Unlock()

	readCtx, cancelRead := context.WithCancel(ctx)
	defer cancelRead()
	sem := make(chan struct{}, maxConcurrentHandlers)
	errCh := make(chan error, 1)
	scannerDone := make(chan struct{})

	go func() {
		var readErr error
		defer func() {
			failErr := readErr
			if failErr == nil {
				failErr = io.EOF
			}
			c.closePending(failErr)
			cancelRead()
			errCh <- readErr
			close(scannerDone)
		}()
		sc := bufio.NewScanner(r)
		sc.Buffer(make([]byte, 64*1024), 8*1024*1024)
		for sc.Scan() {
			line := sc.Text()
			if line != "" {
				c.dispatchFrame(readCtx, sem, line)
			}
		}
		readErr = sc.Err()
	}()

	closeReaderAndWaitScanner := func() {
		if closer, ok := r.(io.Closer); ok {
			_ = closer.Close()
			<-scannerDone
		} else {
			select {
			case <-scannerDone:
			default:
			}
		}
	}

	cleanupWriteAndPending := func(closeErr error) {
		c.closePending(closeErr)
		c.writeMu.Lock()
		c.writeLine = nil
		c.writeMu.Unlock()
	}

	if err := c.handshake(readCtx); err != nil {
		c.setStopping()
		cancelRead()
		c.closePending(err)
		closeReaderAndWaitScanner()
		c.handlerWG.Wait()
		cleanupWriteAndPending(err)
		return err
	}

	ticker := time.NewTicker(c.HeartbeatInterval())
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			// Stop spawning new handlers while keeping the scanner alive so in-flight outbox/ack
			// calls can receive their replies before closing the reader.
			c.setStopping()
			c.handlerWG.Wait()
			cancelRead()
			closeReaderAndWaitScanner()
			cleanupWriteAndPending(ctx.Err())
			return ctx.Err()
		case err := <-errCh:
			c.setStopping()
			cancelRead()
			c.handlerWG.Wait()
			<-scannerDone
			cleanupWriteAndPending(err)
			return err
		case <-ticker.C:
			pctx, cancel := context.WithTimeout(readCtx, 10*time.Second)
			_, err := c.Call(pctx, "ping", map[string]any{})
			cancel()
			if err != nil {
				c.setStopping()
				cancelRead()
				c.closePending(err)
				closeReaderAndWaitScanner()
				c.handlerWG.Wait()
				cleanupWriteAndPending(err)
				return fmt.Errorf("heartbeat ping failed: %w", err)
			}
		}
	}
}

func (c *Connector) handshake(ctx context.Context) error {
	c.stateMu.RLock()
	servers := make([]McpServerRef, len(c.mcpServers))
	copy(servers, c.mcpServers)
	caps := normalizeCapabilities(c.Capabilities)
	c.stateMu.RUnlock()

	appendCap := func(cap string) {
		for _, existing := range caps {
			if existing == cap {
				return
			}
		}
		caps = append(caps, cap)
	}
	if c.OnContext != nil {
		appendCap("resources.context")
	}
	if c.OnMedia != nil {
		appendCap("resources.media")
	}

	params := map[string]any{
		"protocolVersion": ProtocolVersion,
		"token":           c.Token,
		"clientInfo": map[string]any{
			"name":     c.Name,
			"version":  c.Version,
			"language": "go",
			"pid":      os.Getpid(),
		},
		"capabilities": caps,
		"mcpServers":   servers,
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
		ConnectorID string    `json:"connectorId"`
		SessionID   string    `json:"sessionId"`
		Bindings    []Binding `json:"bindings"`
		HeartbeatMs int64     `json:"heartbeatMs"`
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
	if res.ConnectorID != "" {
		c.connectorID = res.ConnectorID
	}
	c.sessionID = res.SessionID
	c.bindings = cloneBindings(res.Bindings)
	c.heartbeat = hb
	c.stateMu.Unlock()
	return c.sendRaw(`{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}`)
}

func (c *Connector) spawnHandler(ctx context.Context, sem chan struct{}, fn func()) {
	c.handlerMu.Lock()
	if c.stopping {
		c.handlerMu.Unlock()
		return
	}
	c.handlerWG.Add(1)
	c.handlerMu.Unlock()

	go func() {
		defer c.handlerWG.Done()
		select {
		case sem <- struct{}{}:
			defer func() { <-sem }()
		case <-ctx.Done():
			return
		}
		fn()
	}()
}

func (c *Connector) dispatchFrame(ctx context.Context, sem chan struct{}, raw string) {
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
	if len(paramsTrimmed) == 0 || paramsTrimmed == "null" {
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
			c.spawnHandler(ctx, sem, func() {
				c.handleOutbox(ctx, params)
			})
		case "notifications/bindings/updated":
			var b []Binding
			if rawB, err := json.Marshal(params["bindings"]); err == nil {
				if json.Unmarshal(rawB, &b) == nil {
					c.stateMu.Lock()
					c.bindings = cloneBindings(b)
					c.stateMu.Unlock()
					if cb := c.OnBindingsUpdated; cb != nil {
						snapshot := cloneBindings(b)
						c.spawnHandler(ctx, sem, func() {
							cb(snapshot)
						})
					}
				}
			}
		case "notifications/disconnect":
			reason, _ := params["reason"].(string)
			fmt.Fprintf(os.Stderr, "[%s] disconnected by daemon: %s\n", c.Name, reason)
		}
		return
	}

	switch env.Method {
	case "context/read":
		if c.OnContext == nil {
			c.sendErr(env.ID, -32601, "Method not found: context/read is not implemented")
			return
		}
		handler := c.OnContext
		reqID := append(json.RawMessage(nil), env.ID...)
		c.spawnHandler(ctx, sem, func() {
			c.handleRequest(ctx, reqID, params, handler)
		})
	case "media/fetch":
		if c.OnMedia == nil {
			c.sendErr(env.ID, -32601, "Method not found: media/fetch is not implemented")
			return
		}
		handler := c.OnMedia
		reqID := append(json.RawMessage(nil), env.ID...)
		c.spawnHandler(ctx, sem, func() {
			c.handleRequest(ctx, reqID, params, handler)
		})
	default:
		c.sendErr(env.ID, -32601, "Method not found: "+env.Method)
	}
}

func (c *Connector) handleRequest(
	ctx context.Context,
	id json.RawMessage,
	params map[string]any,
	handler func(context.Context, map[string]any) (map[string]any, error),
) {
	defer func() {
		if r := recover(); r != nil {
			c.sendErr(id, -32000, fmt.Sprintf("request handler panic: %v", r))
		}
	}()
	res, err := handler(ctx, params)
	if err != nil {
		c.sendErr(id, -32000, err.Error())
		return
	}
	if res == nil {
		res = map[string]any{}
	}
	c.sendOK(id, res)
}

func (c *Connector) rpcAckContext(ctx context.Context) (context.Context, context.CancelFunc) {
	timeout := outboxRPCTimeout
	if ctx.Err() != nil {
		timeout = drainOutboxRPCTimeout
	}
	return context.WithTimeout(context.WithoutCancel(ctx), timeout)
}

func (c *Connector) handleOutbox(ctx context.Context, env map[string]any) {
	obID, _ := env["outboxId"].(string)
	lease, _ := env["leaseToken"].(string)
	delivered := false
	defer func() {
		if r := recover(); r != nil {
			fmt.Fprintf(os.Stderr, "[%s] outbox handler panic for %s: %v\n", c.Name, obID, r)
			if !delivered {
				nackCtx, cancel := c.rpcAckContext(ctx)
				defer cancel()
				if err := c.OutboxNack(
					nackCtx,
					obID,
					lease,
					"retryable",
					fmt.Sprintf("outbox handler panic: %v", r),
					0,
				); err != nil {
					fmt.Fprintf(os.Stderr, "[%s] outbox/nack failed after panic for %s: %v\n", c.Name, obID, err)
				}
			}
		}
	}()

	if c.OnOutbox == nil {
		nackCtx, cancel := c.rpcAckContext(ctx)
		defer cancel()
		if err := c.OutboxNack(nackCtx, obID, lease, "permanent", "No outbox handler", 0); err != nil {
			fmt.Fprintf(os.Stderr, "[%s] outbox/nack failed for %s: %v\n", c.Name, obID, err)
		}
		return
	}
	extID, err := c.OnOutbox(ctx, env)
	if err != nil {
		disp := "retryable"
		retryAfterSec := 0
		errMsg := err.Error()
		var obErrPtr *OutboxError
		var obErrVal OutboxError
		if errors.As(err, &obErrPtr) && obErrPtr != nil {
			disp = normalizeDisposition(obErrPtr.Disposition)
			retryAfterSec = obErrPtr.RetryAfterSec
			if obErrPtr.Message != "" {
				errMsg = obErrPtr.Message
			}
		} else if errors.As(err, &obErrVal) {
			disp = normalizeDisposition(obErrVal.Disposition)
			retryAfterSec = obErrVal.RetryAfterSec
			if obErrVal.Message != "" {
				errMsg = obErrVal.Message
			}
		}
		nackCtx, cancel := c.rpcAckContext(ctx)
		defer cancel()
		if nackErr := c.OutboxNack(nackCtx, obID, lease, disp, errMsg, retryAfterSec); nackErr != nil {
			fmt.Fprintf(os.Stderr, "[%s] outbox/nack failed for %s: %v\n", c.Name, obID, nackErr)
		}
		return
	}
	delivered = true
	ackCtx, cancel := c.rpcAckContext(ctx)
	defer cancel()
	if ackErr := c.OutboxAck(ackCtx, obID, lease, extID); ackErr != nil {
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
