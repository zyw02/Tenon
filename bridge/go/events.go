package bridge

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"strings"
	"sync/atomic"
)

const inboxLease = ^uint64(0)
const inboxKey = "bridge.inbox"

// Mode is the dispatch operation for a public ctx event contract.
type Mode string

const (
	Emit      Mode = "emit"
	Parallel  Mode = "parallel"
	Serial    Mode = "serial"
	Bail      Mode = "bail"
	Waterfall Mode = "waterfall"
)

// Event matches the name, mode and compatible version granted to the link.
type Event struct {
	Name  string `json:"name"`
	Mode  Mode   `json:"mode"`
	Major uint16 `json:"major"`
	Minor uint16 `json:"minor"`
}

// Stop distinguishes a serial or bail decision from continuing. A stop
// decision can carry any JSON value, including null or false.
type Stop struct{ Value any }

// Next is the in-flight waterfall continuation. A receiver can call it once.
type Next func() (json.RawMessage, error)

// EventHandler is implemented by handlers with declared receive events.
type EventHandler interface {
	HandleEvent(*Ctx, Event, json.RawMessage, Next) (any, error)
}

var pathMarker = Event{Name: "bridge.paths", Mode: Emit, Major: 1}

func (e Event) valid() bool {
	if !valid(e.Name) || strings.HasPrefix(e.Name, "internal/") || e.Name == pathMarker.Name {
		return false
	}
	switch e.Mode {
	case Emit, Parallel, Serial, Bail, Waterfall:
		return true
	default:
		return false
	}
}

func (e Event) version() string { return fmt.Sprintf("%d.%d", e.Major, e.Minor) }

func (e Event) accepts(wanted Event) bool {
	return e.Name == wanted.Name && e.Mode == wanted.Mode && e.Major == wanted.Major && e.Minor >= wanted.Minor
}

type eventPacket struct {
	identity
	ProtocolVersion, Version, Kind, RequestID, Topic, Hook string
	Phase                                                  Mode
	Payload                                                json.RawMessage
	Sequence                                               *uint64
	Route                                                  []string
}

type eventRoute struct {
	Topic Event
	Path  []string
}

type continuation struct {
	parent string
	stop   context.CancelFunc
	resume chan chan continuationResult
}

type continuationResult struct {
	value json.RawMessage
	err   error
}

type events struct {
	send           map[Event]bool
	receive        map[string]Event
	routes         map[Event][][]string // Protected by runtime.mu.
	steps          map[string]*continuation
	next           atomic.Uint64
	sent, received uint64 // Protected by runtime.send and the reader, respectively.
}

func (r *runtime) eventGrants() error {
	r.events = events{send: map[Event]bool{}, receive: map[string]Event{}, steps: map[string]*continuation{}}
	for _, plugin := range r.Plugins {
		local := map[string]Event{}
		for _, e := range plugin.SendEvents {
			if !e.valid() || local[e.Name].Name != "" {
				return invalid
			}
			local[e.Name] = e
			r.events.send[e] = true
		}
		for _, e := range plugin.ReceiveEvents {
			out := local[e.Name]
			if !e.valid() || r.events.receive[e.Name].Name != "" || (out.Name != "" && out != e) {
				return invalid
			}
			r.events.receive[e.Name] = e
		}
	}
	return nil
}

func (r *runtime) eventOffers() []Event {
	offers := []Event{}
	for _, alias := range r.aliases {
		if slot := r.mounted[alias]; slot != nil {
			offers = append(offers, slot.plugin.ReceiveEvents...)
		}
	}
	if len(r.events.send)+len(r.events.receive) > 0 {
		offers = append(offers, pathMarker)
	}
	return offers
}

func (r *runtime) eventCatalog(topics []Event, advertised []eventRoute) error {
	if len(r.events.send)+len(r.events.receive) == 0 {
		return nil
	}
	if len(topics) > 4096 || len(advertised) > 4096 {
		return invalid
	}
	seen := map[string]bool{}
	routes := make([]eventRoute, 0, len(topics)+len(advertised))
	for _, e := range topics {
		if seen[e.Name] || (e != pathMarker && !e.valid()) {
			return invalid
		}
		seen[e.Name] = true
		if e != pathMarker {
			routes = append(routes, eventRoute{e, []string{r.Peer}})
		}
	}
	if len(advertised) > 0 && !seen[pathMarker.Name] {
		return invalid
	}
	for _, route := range advertised {
		if !route.Topic.valid() || len(route.Path) < 2 || len(route.Path) > 8 || route.Path[len(route.Path)-1] != r.Peer {
			return invalid
		}
		visited := map[string]bool{r.ID: true}
		for _, hop := range route.Path {
			if !valid(hop) || visited[hop] {
				return invalid
			}
			visited[hop] = true
		}
		routes = append(routes, route)
	}
	sort.Slice(routes, func(i, j int) bool {
		a, b := routes[i].Path, routes[j].Path
		if len(a) != len(b) {
			return len(a) < len(b)
		}
		return strings.Join(a, "\x00") < strings.Join(b, "\x00")
	})
	byTopic := map[Event][][]string{}
	for e := range r.events.send {
		origins := map[string]bool{}
		for _, candidate := range routes {
			path := candidate.Path
			if candidate.Topic.accepts(e) && !origins[path[0]] {
				origins[path[0]] = true
				byTopic[e] = append(byTopic[e], path[:len(path)-1])
			}
		}
	}
	r.mu.Lock()
	r.events.routes = byTopic
	r.mu.Unlock()
	return nil
}

func (r *runtime) eventOwner(e Event) (*instance, Event, bool) {
	grant, allowed := r.events.receive[e.Name]
	if !allowed || !grant.accepts(e) {
		return nil, Event{}, false
	}
	for _, slot := range r.mounted {
		for _, offered := range slot.plugin.ReceiveEvents {
			if offered == grant {
				return slot, grant, true
			}
		}
	}
	return nil, grant, true
}

func (r *runtime) decodeEvent(raw []byte, notify bool) (Event, eventPacket, error) {
	var p eventPacket
	e := Event{}
	if json.Unmarshal(raw, &p) != nil || p.identity != r.remote || p.ProtocolVersion != "0.1" ||
		p.Payload == nil || len(p.Route) != 0 {
		return e, p, invalid
	}
	if _, err := fmt.Sscanf(p.Version, "%d.%d", &e.Major, &e.Minor); err != nil || e.version() != p.Version {
		return e, p, invalid
	}
	switch {
	case p.Kind == "event" && notify == (p.Sequence != nil):
		e.Name, e.Mode = p.Topic, Parallel
		if notify {
			e.Mode = Emit
		}
	case !notify && p.Kind == "hook" && valid(p.RequestID):
		if p.Phase != Bail && p.Phase != Serial && p.Phase != Waterfall {
			return e, p, invalid
		}
		e.Name, e.Mode = p.Hook, p.Phase
	default:
		return e, p, invalid
	}
	if !e.valid() {
		return e, p, invalid
	}
	return e, p, nil
}

func (c *Ctx) eventRoutes(e Event, mode Mode) ([][]string, error) {
	if c.Err() != nil || c.bound == nil || (mode != Emit && c.parent.RequestID == "") {
		return nil, offline
	}
	for _, sent := range c.bound.plugin.SendEvents {
		if sent == e && e.Mode == mode {
			c.r.mu.Lock()
			defer c.r.mu.Unlock()
			return c.r.events.routes[e], nil
		}
	}
	return nil, errors.New("undeclared event or mode")
}

func (r *runtime) eventMessage(e Event, payload any, path []string) jsonMap {
	msg := jsonMap{"source": r.ID, "scopeId": r.Scope, "revision": 1,
		"protocolVersion": "0.1", "version": e.version(), "payload": payload}
	if len(path) > 0 {
		msg["route"] = path
	}
	if e.Mode == Emit || e.Mode == Parallel {
		msg["kind"], msg["topic"] = "event", e.Name
	} else {
		msg["kind"], msg["hook"], msg["phase"] = "hook", e.Name, e.Mode
		msg["requestId"] = fmt.Sprintf("go-event.%d", r.events.next.Add(1))
	}
	return msg
}

// Emit sends an ordered event without waiting for a response.
func (c *Ctx) Emit(e Event, payload any) error {
	routes, err := c.eventRoutes(e, Emit)
	if err != nil {
		return err
	}
	r := c.r
	r.send.Lock()
	defer r.send.Unlock()
	if r.closing || c.Err() != nil {
		return offline
	}
	for _, path := range routes {
		n := r.events.sent + 1
		msg := r.eventMessage(e, payload, path)
		msg["sequence"] = n
		if err := r.frame(notify, n, 0, msg); err != nil {
			return err
		}
		r.events.sent = n
	}
	return nil
}

// Parallel dispatches to each advertised listener origin and waits for completion.
func (c *Ctx) Parallel(e Event, payload any) error {
	routes, err := c.eventRoutes(e, Parallel)
	if err != nil {
		return err
	}
	if len(routes) == 0 {
		return nil
	}
	body, err := json.Marshal(payload)
	if err != nil {
		return err
	}
	done := make(chan error, len(routes))
	for _, path := range routes {
		go func() {
			_, err := c.eventCall(e, json.RawMessage(body), path, nil)
			done <- err
		}()
	}
	var failures []error
	for range routes {
		if err := <-done; err != nil {
			failures = append(failures, err)
		}
	}
	return errors.Join(failures...)
}

// Serial returns the first stop decision, or nil when every listener continues.
// A received Stop.Value contains json.RawMessage.
func (c *Ctx) Serial(e Event, payload any) (*Stop, error) {
	return c.eventDecision(e, payload, Serial)
}

// Bail returns the first stop from synchronous listeners. The caller waits on the link.
func (c *Ctx) Bail(e Event, payload any) (*Stop, error) {
	return c.eventDecision(e, payload, Bail)
}

func (c *Ctx) eventDecision(e Event, payload any, mode Mode) (*Stop, error) {
	routes, err := c.eventRoutes(e, mode)
	if err != nil {
		return nil, err
	}
	for _, path := range routes {
		value, err := c.eventCall(e, payload, path, nil)
		if err != nil {
			return nil, err
		}
		var reply struct {
			Action string
			Value  json.RawMessage
		}
		if json.Unmarshal(value, &reply) != nil {
			return nil, invalid
		}
		switch {
		case reply.Action == "continue" && reply.Value == nil:
		case reply.Action == "stop" && reply.Value != nil:
			return &Stop{Value: reply.Value}, nil
		default:
			return nil, invalid
		}
	}
	return nil, nil
}

// Waterfall resumes the next step only when the currently running listener requests it.
func (c *Ctx) Waterfall(e Event, payload any, terminal Next) (json.RawMessage, error) {
	if terminal == nil {
		return nil, invalid
	}
	routes, err := c.eventRoutes(e, Waterfall)
	if err != nil {
		return nil, err
	}
	var advance func(int) (json.RawMessage, error)
	advance = func(i int) (json.RawMessage, error) {
		if i == len(routes) {
			return terminal()
		}
		return c.eventCall(e, payload, routes[i], func() (json.RawMessage, error) { return advance(i + 1) })
	}
	return advance(0)
}

func (c *Ctx) eventCall(e Event, payload any, path []string, next Next) (json.RawMessage, error) {
	msg := c.r.eventMessage(e, payload, path)
	if next == nil {
		return c.call(inboxKey, c.r.ID, "deliver", "1.0", inboxLease, msg, "", nil)
	}
	return c.call(inboxKey, c.r.ID, "deliver", "1.0", inboxLease, msg, msg["requestId"].(string), next)
}

func (r *runtime) runEvent(slot *instance, e Event, c *Ctx, p eventPacket) (any, error) {
	var next Next
	if e.Mode == Waterfall {
		var used atomic.Bool
		next = func() (json.RawMessage, error) {
			if !used.CompareAndSwap(false, true) {
				return nil, errors.New("continuation already used")
			}
			return c.call(inboxKey, r.ID, "proceed", "1.0", inboxLease, p.RequestID, "", nil)
		}
	}
	value, err := slot.handler.(EventHandler).HandleEvent(c, e, p.Payload, next)
	if err != nil {
		return nil, err
	}
	switch e.Mode {
	case Serial, Bail:
		if value == nil {
			return jsonMap{"action": "continue"}, nil
		}
		if stop, ok := value.(Stop); ok {
			return jsonMap{"action": "stop", "value": stop.Value}, nil
		}
		return nil, invalid
	case Waterfall:
		return value, nil
	default:
		return nil, nil
	}
}

func (r *runtime) notification(n uint64, body []byte) error {
	e, p, err := r.decodeEvent(body, true)
	if err != nil || *p.Sequence != n || n != r.events.received+1 {
		return invalid
	}
	slot, grant, allowed := r.eventOwner(e)
	if !allowed {
		return invalid
	}
	r.events.received = n
	if slot != nil {
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()
		_, failure := invoke(&Ctx{ctx, message{}, slot, r}, func(c *Ctx) (any, error) {
			return r.runEvent(slot, grant, c, p)
		})
		if failure != "" {
			return errors.New(failure)
		}
	}
	return nil
}

func (r *runtime) eventInbox(m message, t ticket, size int) error {
	if m.Key != inboxKey || m.Name == nil || *m.Name != r.Peer || m.Version != "1.0" {
		return r.answer(m, t, nil, "revoked", false)
	}
	switch m.Method {
	case "deliver":
		e, packet, err := r.decodeEvent(m.Payload, false)
		if err != nil {
			return r.answer(m, t, nil, "invalid_arguments", false)
		}
		slot, grant, _ := r.eventOwner(e)
		if slot != nil {
			return r.admit(m, t, size, slot, "", nil, func(c *Ctx) (any, error) {
				return r.runEvent(slot, grant, c, packet)
			})
		}
	case "proceed":
		var token string
		if json.Unmarshal(m.Payload, &token) != nil || !valid(token) || m.ParentRequestID == "" {
			return r.answer(m, t, nil, "invalid_arguments", false)
		}
		r.mu.Lock()
		step := r.events.steps[token]
		r.mu.Unlock()
		if step != nil && step.parent == m.ParentRequestID {
			return r.admit(m, t, size, nil, token, step, func(ctx *Ctx) (any, error) {
				reply := make(chan continuationResult, 1)
				select {
				case step.resume <- reply:
				case <-ctx.Done():
					return nil, ctx.Err()
				}
				select {
				case result := <-reply:
					return result.value, result.err
				case <-ctx.Done():
					return nil, ctx.Err()
				}
			})
		}
	}
	return r.answer(m, t, nil, "revoked", false)
}
