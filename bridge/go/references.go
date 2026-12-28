// Explicit, activation-scoped references for the native Bridge.
package bridge

import (
	"context"
	"crypto/rand"
	"encoding/json"
	"errors"
	"sync"
	"time"
)

const referencesKey = "bridge.references"
const referenceTimeout = 30 * time.Second

// ReferenceGrant declares the operations needed by a plugin using remote references.
func ReferenceGrant() Service {
	return Service{Key: referencesKey, Major: 1, Methods: map[string]uint8{"invoke": 2, "reserve": 1, "claim": 1, "release": 1}}
}

func referenceOffer() Service {
	s := ReferenceGrant()
	s.Methods["retain"], s.Methods["reap_reservation"] = 1, 1
	return s
}

type token [16]byte
type handle struct {
	Identity token `json:"identity"`
	Grant    token `json:"grant"`
}

// Reference copies share a single grant. Use Retain for independent release.
type Reference struct{ h handle }

func (r Reference) String() string               { return "Reference(..)" }
func (r Reference) MarshalJSON() ([]byte, error) { return json.Marshal(r.h) }
func (r *Reference) UnmarshalJSON(data []byte) error {
	// encoding/json silently pads/truncates fixed arrays and treats null as zero.
	var fields map[string][]*uint8
	if json.Unmarshal(data, &fields) != nil || len(fields) != 2 {
		return invalid
	}
	var h handle
	for key, dst := range map[string]*token{"identity": &h.Identity, "grant": &h.Grant} {
		if len(fields[key]) != len(dst) {
			return invalid
		}
		for i, b := range fields[key] {
			if b == nil {
				return invalid
			}
			dst[i] = *b
		}
	}
	r.h = h
	return nil
}

func (r Reference) invoke(ctx *Ctx, op any) (json.RawMessage, error) {
	return ctx.Call(referencesKey, "invoke", r, op)
}
func (r Reference) Call(ctx *Ctx, payload any) (json.RawMessage, error) {
	return r.invoke(ctx, jsonMap{"Call": payload})
}
func (r Reference) Get(ctx *Ctx, name string) (json.RawMessage, error) {
	return r.invoke(ctx, jsonMap{"Get": name})
}
func (r Reference) Method(ctx *Ctx, name string, payload any) (json.RawMessage, error) {
	return r.invoke(ctx, jsonMap{"Method": []any{name, payload}})
}
func (r Reference) Await(ctx *Ctx) (json.RawMessage, error) {
	return r.invoke(ctx, "Await")
}
func (r Reference) Release(ctx *Ctx) error {
	_, err := ctx.Call(referencesKey, "release", r)
	return err
}

// Retain uses a reservation followed by confirmation. If both confirmation
// and cleanup fail, the returned child can be released again with a fresh Ctx.
func (r Reference) Retain(ctx *Ctx) (Reference, error) {
	raw, err := ctx.Call(referencesKey, "reserve", r)
	if err != nil {
		return Reference{}, err
	}
	var child Reference
	if json.Unmarshal(raw, &child) != nil || child.h.Identity != r.h.Identity || child == r {
		return Reference{}, invalid
	}
	if _, err = ctx.Call(referencesKey, "claim", child); err != nil {
		if cleanup := child.Release(ctx); cleanup != nil {
			return child, errors.Join(err, cleanup)
		}
		return Reference{}, err
	}
	return child, nil
}

// ObjectOperation carries a Get (Method=false) or a Method. The plugin
// explicitly selects which properties and methods may be used.
type ObjectOperation struct {
	Name    string
	Method  bool
	Payload json.RawMessage
}

type target struct {
	id       token
	function func(*Ctx, json.RawMessage) (any, error)
	object   func(*Ctx, ObjectOperation) (any, error)
	future   *deferred
}

type grant struct {
	*target
	source token
	until  time.Time // zero after confirmation
}

// Publisher is owned by one plugin activation on one connection.
type Publisher struct {
	mu                          sync.Mutex
	grants                      map[token]grant
	capacity, running, buffered int
}

func newPublisher(capacity int) *Publisher {
	return &Publisher{grants: make(map[token]grant), capacity: capacity}
}

// Publisher requires a positive Plugin.ReferenceCapacity.
func (c *Ctx) Publisher() (*Publisher, error) {
	if c.bound == nil || c.bound.publisher == nil || c.Err() != nil {
		return nil, offline
	}
	return c.bound.publisher, nil
}

func (p *Publisher) allocate(g grant) (Reference, error) {
	if p.grants == nil {
		return Reference{}, offline
	}
	if len(p.grants) >= p.capacity {
		now := time.Now()
		for id, entry := range p.grants {
			if !entry.until.IsZero() && !now.Before(entry.until) {
				delete(p.grants, id)
			}
		}
		if len(p.grants) >= p.capacity {
			return Reference{}, errors.New("reference capacity exhausted")
		}
	}
	var id token
	if _, err := rand.Read(id[:]); err != nil {
		return Reference{}, err
	}
	if _, exists := p.grants[id]; exists {
		return Reference{}, invalid
	}
	p.grants[id] = g
	return Reference{handle{g.id, id}}, nil
}

func (p *Publisher) publish(t *target) (Reference, error) {
	if _, err := rand.Read(t.id[:]); err != nil {
		return Reference{}, err
	}
	return p.allocate(grant{target: t})
}

func (p *Publisher) Function(f func(*Ctx, json.RawMessage) (any, error)) (Reference, error) {
	if f == nil {
		return Reference{}, invalid
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.publish(&target{function: f})
}

func (p *Publisher) Object(f func(*Ctx, ObjectOperation) (any, error)) (Reference, error) {
	if f == nil {
		return Reference{}, invalid
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.publish(&target{object: f})
}

// Future executes work once. Work must honor cancellation and must not
// capture an invocation's Ctx. Each waiter can cancel independently.
func (p *Publisher) Future(timeout time.Duration, work func(context.Context) (any, error)) (Reference, error) {
	p.mu.Lock()
	defer p.mu.Unlock()
	if timeout <= 0 || timeout > referenceTimeout || work == nil || p.running >= p.capacity {
		return Reference{}, invalid
	}
	f := &deferred{ready: make(chan struct{})}
	r, err := p.publish(&target{future: f})
	if err != nil {
		return Reference{}, err
	}
	f.ctx, f.cancel = context.WithTimeout(context.Background(), timeout)
	p.running++
	go func() {
		var raw json.RawMessage
		defer func() {
			failed := recover() != nil
			p.mu.Lock()
			defer p.mu.Unlock()
			p.running--
			if !failed && f.ctx.Err() == nil && len(raw) <= frameLimit && len(raw) <= byteLimit-p.buffered {
				f.value = raw
				p.buffered += len(raw)
			}
			close(f.ready)
			f.cancel()
		}()
		if f.ctx.Err() != nil {
			return
		}
		if v, err := work(f.ctx); err == nil {
			if data, err := json.Marshal(v); err == nil {
				raw = data
			}
		}
	}()
	return r, nil
}

type deferred struct {
	ctx    context.Context
	cancel context.CancelFunc
	ready  chan struct{}
	value  json.RawMessage
}

func (p *Publisher) stop(t *target) {
	if f := t.future; f != nil {
		f.cancel()
		p.buffered -= len(f.value)
		f.value = nil
	}
}

func (p *Publisher) close() {
	p.mu.Lock()
	defer p.mu.Unlock()
	for _, g := range p.grants {
		p.stop(g.target)
	}
	p.grants = nil
}

// Revoke withdraws all grants for the same object, including retained copies.
func (p *Publisher) Revoke(r Reference) error {
	p.mu.Lock()
	defer p.mu.Unlock()
	found := false
	for id, g := range p.grants {
		if g.id == r.h.Identity {
			found = true
			delete(p.grants, id)
			p.stop(g.target)
		}
	}
	if !found {
		return offline
	}
	return nil
}

func (p *Publisher) change(method string, h handle) (any, error) {
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.grants == nil {
		return nil, offline
	}
	g, ok := p.grants[h.Grant]
	if method == "reap_reservation" && !ok {
		return true, nil
	}
	if !ok || h.Identity != g.id {
		return nil, offline
	}
	if method == "release" {
		delete(p.grants, h.Grant)
		if !g.until.IsZero() {
			return nil, nil
		}
		last := true
		for id, entry := range p.grants {
			if !entry.until.IsZero() && entry.source == h.Grant {
				delete(p.grants, id)
			} else if entry.target == g.target {
				last = false
			}
		}
		if last {
			p.stop(g.target)
		}
		return nil, nil
	}
	if !g.until.IsZero() && !time.Now().Before(g.until) {
		delete(p.grants, h.Grant)
		if method == "reap_reservation" {
			return true, nil
		}
		return nil, offline
	}
	if method == "reap_reservation" {
		return false, nil
	}
	if method == "claim" {
		// Removing a parent synchronously removes all its unclaimed children.
		p.grants[h.Grant] = grant{target: g.target}
		return nil, nil
	}
	if !g.until.IsZero() {
		return nil, offline
	}
	switch method {
	case "retain":
		return p.allocate(g)
	case "reserve":
		return p.allocate(grant{g.target, h.Grant, time.Now().Add(referenceTimeout)})
	}
	return nil, invalid
}

func (p *Publisher) handle(ctx *Ctx, method string, payload json.RawMessage) (any, error) {
	var r Reference
	if method != "invoke" {
		if json.Unmarshal(payload, &r) != nil {
			return nil, invalid
		}
		return p.change(method, r.h)
	}
	var pair []json.RawMessage
	if json.Unmarshal(payload, &pair) != nil || len(pair) != 2 || json.Unmarshal(pair[0], &r) != nil {
		return nil, invalid
	}
	p.mu.Lock()
	g, ok := p.grants[r.h.Grant]
	p.mu.Unlock()
	if !ok || g.id != r.h.Identity || !g.until.IsZero() {
		return nil, offline
	}
	if f := g.future; f != nil {
		var op string
		if json.Unmarshal(pair[1], &op) != nil || op != "Await" {
			return nil, invalid
		}
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		case <-f.ready:
		case <-f.ctx.Done():
		}
		p.mu.Lock()
		defer p.mu.Unlock()
		if f.value == nil {
			return nil, offline
		}
		return f.value, nil
	}
	var op map[string]json.RawMessage
	if json.Unmarshal(pair[1], &op) != nil || len(op) != 1 {
		return nil, invalid
	}
	if g.function != nil && op["Call"] != nil {
		return g.function(ctx, op["Call"])
	}
	if g.object != nil {
		name := op["Get"]
		var input ObjectOperation
		if raw := op["Method"]; raw != nil {
			var args []json.RawMessage
			if json.Unmarshal(raw, &args) != nil || len(args) != 2 {
				return nil, invalid
			}
			name, input.Payload, input.Method = args[0], args[1], true
		}
		if json.Unmarshal(name, &input.Name) == nil && valid(input.Name) {
			return g.object(ctx, input)
		}
	}
	return nil, invalid
}
