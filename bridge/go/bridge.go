// Package bridge serves registered AIOS plugins on a private pipe or an
// authenticated duplex stream. Its only dependencies are the Go standard library.
package bridge

import (
	"bytes"
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"reflect"
	"sort"
	"strings"
	"sync"
	"time"
	"unicode"
)

const (
	hello = iota + 1
	catalog
	desired
	ack
	request
	response
	cancel
	notify
	ping
	pong
	finish
)
const frameLimit = 1 << 20
const byteLimit = 8 << 20
const callLimit = 1024

var invalid = errors.New("invalid bridge message")
var offline = errors.New("service is unavailable")

type jsonMap = map[string]any
type Service struct {
	Key, Name    string
	Major, Minor uint16
	Methods      map[string]uint8
}
type Handler interface {
	// For a unary method, payload contains the argument itself. For zero
	// arguments it is null, and for two or more it is a JSON array.
	Handle(*Ctx, string, json.RawMessage) (any, error)
	Close()
}
type Plugin struct {
	// ReferenceCapacity opts this plugin into publishing bridge.references
	// and bounds the number of live grants including pending reservations.
	ReferenceCapacity int
	Provide           Service // The zero value is valid for an event-only plugin.
	Inject            []Service
	SendEvents        []Event
	ReceiveEvents     []Event
	// Synchronous local validation/factory. A rejected change preserves
	// the previous instance. Do not call out to other services in Activate.
	Activate func(json.RawMessage) (Handler, error)
}
type Config struct {
	ID, Peer, Scope string
	Plugins         map[string]Plugin
}

type key struct {
	Service string
	Name    *string
	Major   uint16
}
type address struct {
	service, name string
	major         uint16
}

func (s Service) address() address { return address{s.Key, s.Name, s.Major} }
func (s Service) version() string  { return fmt.Sprintf("%d.%d", s.Major, s.Minor) }
func (s Service) valid() bool {
	if !valid(s.Key) || (s.Name != "" && !valid(s.Name)) || len(s.Methods) == 0 {
		return false
	}
	for k := range s.Methods {
		if !valid(k) {
			return false
		}
	}
	return true
}
func valid(s string) bool {
	return len(s) > 0 && len(s) <= 192 && strings.TrimSpace(s) == s && strings.IndexFunc(s, unicode.IsControl) < 0
}

type offer struct {
	Key     key
	Minor   uint16
	Methods map[string]uint8
	Lease   uint64
	Path    []string
}

func (o offer) address() address {
	a := address{service: o.Key.Service, major: o.Key.Major}
	if o.Key.Name != nil {
		a.name = *o.Key.Name
	}
	return a
}
func (o offer) accept(s Service) bool {
	if o.Lease == 0 || o.Minor < s.Minor {
		return false
	}
	for m, n := range s.Methods {
		if v, ok := o.Methods[m]; !ok || v != n {
			return false
		}
	}
	return true
}

type instance struct {
	publisher  *Publisher
	references offer
	plugin     Plugin
	offer      offer
	input      json.RawMessage
	deps       []uint64
	handler    Handler
	mu         sync.Mutex
	calls      int
	retired    bool
}

func (i *instance) release(retire bool) {
	i.mu.Lock()
	if retire {
		i.retired = true
		if i.publisher != nil {
			i.publisher.close()
		}
	} else {
		i.calls--
	}
	stop := i.retired && i.calls == 0
	i.mu.Unlock()
	if stop {
		i.handler.Close()
	}
}

type identity struct {
	Source, ScopeID string
	Revision        uint64
}

// ApplicationError is an explicitly public service failure. Data holds one
// JSON value; the complete public detail must fit in 8 KiB. Ordinary errors
// and panic details are never sent to another process.
type ApplicationError struct {
	Name    string          `json:"name"`
	Code    string          `json:"code"`
	Message string          `json:"message"`
	Data    json.RawMessage `json:"data"`
}

func (e *ApplicationError) Error() string { return e.Message }
func (e *ApplicationError) wire() string {
	if e == nil || strings.TrimSpace(e.Message) == "" {
		return ""
	}
	for _, id := range []string{e.Name, e.Code} {
		if len(id) == 0 || len(id) > 128 || strings.IndexFunc(id, func(c rune) bool {
			return !(c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= '0' && c <= '9' || c == '.' || c == '_' || c == '-')
		}) >= 0 {
			return ""
		}
	}
	wire, err := json.Marshal(e)
	if err != nil || len(wire) > 8192 {
		return ""
	}
	return string(wire)
}

type receipt struct {
	Code, Message, Stage string
	Started              *bool
}

func (f receipt) application() *ApplicationError {
	if f.Code != "application_error" || f.Stage != "execution" || f.Started == nil || !*f.Started || len(f.Message) > 8192 {
		return nil
	}
	var public ApplicationError
	dec := json.NewDecoder(strings.NewReader(f.Message))
	dec.DisallowUnknownFields()
	if !json.Valid([]byte(f.Message)) || dec.Decode(&public) != nil || public.Data == nil || public.wire() == "" {
		return nil
	}
	return &public
}

type message struct {
	Error receipt
	identity
	ProtocolVersion, Version, Kind, RequestID, ParentRequestID, Key, Method, Status string
	Name                                                                            *string
	Payload                                                                         json.RawMessage
	Deadline                                                                        *int64
}
type ticket struct {
	seq, lease uint64
	version    string
}
type pending struct {
	ticket
	reply chan message
}
type active struct {
	ticket
	stop context.CancelFunc
}
type runtime struct {
	Config
	aliases                                                          []string
	max, queued                                                      int
	writer                                                           io.Writer
	send                                                             sync.Mutex // request serial allocation + write is one operation
	serial, issued, seen, revision, selected, confirmed, lease, high uint64
	remote                                                           identity
	offered                                                          map[address]offer
	rows                                                             map[string]json.RawMessage
	waiting                                                          []string
	mounted                                                          map[string]*instance
	mu                                                               sync.Mutex
	closing                                                          bool
	done                                                             chan struct{}
	calls                                                            map[string]active
	pending                                                          map[string]pending
	jobs                                                             sync.WaitGroup
	events                                                           events
}

func (r *runtime) frame(tag byte, n, lease uint64, body any) error {
	var data []byte
	var err error
	if body != nil {
		data, err = json.Marshal(body)
		if err != nil {
			return err
		}
	}
	if len(data)+17 > r.max {
		return errors.New("message too large")
	}
	var head [21]byte
	binary.BigEndian.PutUint32(head[:4], uint32(len(data)+17))
	head[4] = tag
	binary.BigEndian.PutUint64(head[5:13], n)
	binary.BigEndian.PutUint64(head[13:], lease)
	if _, err = r.writer.Write(head[:]); err != nil {
		return err
	}
	if len(data) > 0 {
		_, err = r.writer.Write(data)
	}
	return err
}
func (r *runtime) write(tag byte, n, lease uint64, body any) error {
	r.send.Lock()
	defer r.send.Unlock()
	if r.closing {
		return offline
	}
	if tag == finish {
		r.closing = true
	}
	return r.frame(tag, n, lease, body)
}
func (r *runtime) advertise() error {
	services := make([]any, 0, len(r.mounted))
	for _, alias := range r.aliases {
		i := r.mounted[alias]
		if i == nil || i.offer.Lease == 0 {
			continue
		}
		for _, o := range []offer{i.offer, i.references} {
			if o.Lease != 0 {
				services = append(services, jsonMap{"key": jsonMap{"service": o.Key.Service, "major": o.Key.Major, "name": o.Key.Name},
					"minor": o.Minor, "lease": o.Lease, "methods": o.Methods, "path": []string{r.ID}})
			}
		}
	}
	r.revision++
	return r.write(catalog, r.revision, 0, jsonMap{"plugins": r.aliases, "services": services, "topics": r.eventOffers()})
}
func (r *runtime) selectRows(rows map[string]json.RawMessage) (bool, error) {
	for alias := range rows {
		if _, ok := r.Plugins[alias]; !ok {
			return false, nil
		}
	}
	next := map[string]*instance{}
	waiting := []string{}
	var staged []*instance
	committed := false
	defer func() {
		if !committed {
			for _, i := range staged {
				i.release(true)
			}
		}
	}()
outer:
	for _, alias := range r.aliases {
		config, yes := rows[alias]
		if !yes {
			continue
		}
		plugin := r.Plugins[alias]
		deps := []uint64{}
		for _, dep := range plugin.Inject {
			remote := r.offered[dep.address()]
			if !remote.accept(dep) {
				waiting = append(waiting, alias)
				continue outer
			}
			deps = append(deps, remote.Lease)
		}
		if old := r.mounted[alias]; old != nil && bytes.Equal(old.input, config) && reflect.DeepEqual(old.deps, deps) {
			next[alias] = old
			continue
		}
		h, err := plugin.Activate(bytes.Clone(config))
		if err != nil || h == nil {
			return false, nil
		}
		if _, ok := h.(EventHandler); len(plugin.ReceiveEvents) > 0 && !ok {
			h.Close()
			return false, nil
		}
		s := plugin.Provide
		k := key{Service: s.Key, Major: s.Major}
		if s.Name != "" {
			k.Name = &s.Name
		}
		var lease uint64
		if s.Key != "" {
			count := uint64(1)
			if plugin.ReferenceCapacity > 0 {
				count++
			}
			if r.lease >= inboxLease-count {
				h.Close()
				return false, invalid
			}
			r.lease++
			lease = r.lease
		}
		i := &instance{plugin: plugin, offer: offer{Key: k, Minor: s.Minor, Methods: s.Methods, Lease: lease},
			input: config, deps: deps, handler: h}
		if plugin.ReferenceCapacity > 0 {
			r.lease++
			spec := referenceOffer()
			i.references = offer{Key: key{Service: spec.Key, Major: spec.Major}, Methods: spec.Methods, Lease: r.lease}
			i.publisher = newPublisher(plugin.ReferenceCapacity)
		}
		staged = append(staged, i)
		next[alias] = i
	}
	previous := r.mounted
	r.rows, r.waiting, r.mounted = rows, waiting, next
	committed = true
	for a, i := range previous {
		if next[a] != i {
			i.release(true)
		}
	}
	if len(next) != len(previous) || len(staged) > 0 {
		return true, r.advertise()
	}
	return true, nil
}
func (r *runtime) receiveCatalog(n uint64, body []byte) error {
	if n <= r.seen {
		return nil
	}
	var listing struct {
		Services  []offer
		Topics    []Event
		Listeners []eventRoute
	}
	if json.Unmarshal(body, &listing) != nil || listing.Services == nil {
		return invalid
	}
	available := map[address]offer{}
	leases := map[uint64]bool{}
	high := r.high
	for _, o := range listing.Services {
		a := o.address()
		if o.Lease == 0 || o.Lease == inboxLease || o.Key.Service == inboxKey || available[a].Lease != 0 || leases[o.Lease] ||
			(o.Lease <= r.high && !reflect.DeepEqual(o, r.offered[a])) ||
			len(o.Path) == 0 || len(o.Path) > 8 || o.Path[len(o.Path)-1] != r.Peer {
			return invalid
		}
		seen := map[string]bool{r.ID: true}
		for _, hop := range o.Path {
			if !valid(hop) || seen[hop] {
				return invalid
			}
			seen[hop] = true
		}
		available[a] = o
		leases[o.Lease] = true
		high = max(high, o.Lease)
	}
	if err := r.eventCatalog(listing.Topics, listing.Listeners); err != nil {
		return err
	}
	r.offered, r.high = available, high
	if r.seen == 0 {
		if err := r.write(desired, 1, 0, jsonMap{}); err != nil {
			return err
		}
	}
	r.seen = n
	previous := r.waiting
	if ok, err := r.selectRows(r.rows); err != nil {
		return err
	} else if !ok {
		return invalid
	}
	if r.confirmed != 0 && !reflect.DeepEqual(previous, r.waiting) {
		return r.write(ack, r.confirmed, 0, jsonMap{"accepted": true, "waiting": r.waiting})
	}
	return nil
}
func (r *runtime) control(tag byte, n uint64, b []byte) error {
	switch tag {
	case catalog:
		return r.receiveCatalog(n, b)
	case desired:
		var rows map[string]json.RawMessage
		if n <= r.selected || r.seen == 0 || json.Unmarshal(b, &rows) != nil || rows == nil {
			return invalid
		}
		r.selected = n
		ok, err := r.selectRows(rows)
		if err != nil {
			return err
		}
		wait := []string{}
		if ok {
			r.confirmed = n
			wait = r.waiting
		}
		return r.write(ack, n, 0, jsonMap{"accepted": ok, "waiting": wait})
	case ack:
		var a struct {
			Accepted bool
			Waiting  []string
		}
		if n != 1 || json.Unmarshal(b, &a) != nil || !a.Accepted || len(a.Waiting) > 0 {
			return invalid
		}
		return nil
	}
	return invalid
}

// Ctx is valid only until this invocation returns. It embeds a cancellable
// context and exposes the declared service dependencies and event send grants.
type Ctx struct {
	context.Context
	parent message
	bound  *instance
	r      *runtime
}

func (r *runtime) base(kind, id, version string) jsonMap {
	return jsonMap{"source": r.ID, "scopeId": r.Scope, "revision": 1, "protocolVersion": "0.1", "kind": kind, "requestId": id, "version": version}
}
func (c *Ctx) Call(service, method string, args ...any) (json.RawMessage, error) {
	return c.CallNamed(service, "", method, args...)
}
func (c *Ctx) CallNamed(service, name, method string, args ...any) (json.RawMessage, error) {
	if c.bound == nil {
		return nil, offline
	}
	var lease uint64
	var version string
	for idx, d := range c.bound.plugin.Inject {
		if n, ok := d.Methods[method]; ok && service == d.Key && name == d.Name && len(args) == int(n) {
			lease = c.bound.deps[idx]
			version = d.version()
			break
		}
	}
	if lease == 0 {
		return nil, offline
	}
	var payload any
	switch len(args) {
	case 0:
	case 1:
		payload = args[0]
	default:
		payload = args
	}
	return c.call(service, name, method, version, lease, payload, "", nil)
}

func (c *Ctx) call(service, name, method, version string, lease uint64, payload any,
	token string, next Next) (json.RawMessage, error) {
	r := c.r
	r.send.Lock()
	if c.Err() != nil || r.closing || c.parent.RequestID == "" {
		r.send.Unlock()
		return nil, offline
	}
	r.serial++
	n := r.serial
	id := fmt.Sprintf("go.%d", n)
	if id == c.parent.RequestID {
		id += ".child"
	}
	body := r.base("request", id, version)
	body["parentRequestId"] = c.parent.RequestID
	body["key"], body["method"] = service, method
	if name != "" {
		body["name"] = name
	}
	if t, ok := c.Deadline(); ok {
		body["deadline"] = t.UnixMilli()
	}
	body["payload"] = payload
	p := pending{ticket{n, lease, version}, make(chan message, 1)}
	r.mu.Lock()
	if len(r.pending) >= callLimit {
		r.mu.Unlock()
		r.send.Unlock()
		return nil, offline
	}
	r.pending[id] = p
	var resume chan chan continuationResult
	if next != nil {
		resume = make(chan chan continuationResult, 1)
		r.events.steps[token] = &continuation{parent: id, resume: resume}
	}
	r.mu.Unlock()
	defer func() {
		r.mu.Lock()
		defer r.mu.Unlock()
		delete(r.pending, id)
		if step := r.events.steps[token]; step != nil {
			delete(r.events.steps, token)
			if step.stop != nil {
				step.stop()
			}
		}
	}()
	err := r.frame(request, n, lease, body)
	r.send.Unlock()
	if err != nil {
		return nil, err
	}
	for {
		select {
		case reply := <-p.reply:
			if reply.Status != "ok" || reply.Payload == nil {
				if public := reply.Error.application(); reply.Status == "error" && public != nil {
					return nil, public
				}
				return nil, errors.New("remote execution failed")
			}
			return reply.Payload, nil
		case reply := <-resume:
			if err := c.Err(); err != nil {
				reply <- continuationResult{err: err}
				continue
			}
			value, err := next()
			reply <- continuationResult{value, err}
		case <-c.Done():
			_ = r.write(cancel, n, lease, r.base("cancel", id, version))
			return nil, c.Err()
		case <-r.done:
			return nil, offline
		}
	}
}
func (r *runtime) answer(m message, t ticket, payload any, code string, started bool) error {
	body := r.base("response", m.RequestID, m.Version)
	if code == "" {
		if data, err := json.Marshal(payload); err == nil && len(data)+512 < r.max {
			body["status"], body["payload"] = "ok", json.RawMessage(data)
		} else {
			code = "invalid_result"
		}
	}
	if code != "" {
		stage := "admission"
		if started {
			stage = "execution"
		}
		body["status"] = "error"
		message := code
		if public, ok := payload.(*ApplicationError); ok && started && code == "application_error" {
			message = public.wire()
			if info, err := json.Marshal(message); message == "" || err != nil || len(info)+512 >= r.max {
				code, message = "execution", "execution"
			}
		}
		body["error"] = jsonMap{"code": code, "message": message, "started": started, "stage": stage}
	}
	return r.write(response, t.seq, t.lease, body)
}
func invoke(c *Ctx, run func(*Ctx) (any, error)) (value any, failure string) {
	defer func() {
		if recover() != nil {
			value = nil
			failure = "panic"
		}
	}()
	if c.Err() != nil {
		return nil, "cancelled"
	}
	value, err := run(c)
	if err != nil {
		if public, ok := err.(*ApplicationError); ok && public != nil {
			return public, "application_error"
		}
		return nil, "execution"
	}
	return value, ""
}
func (r *runtime) serve(m message, t ticket, size int) error {
	if t.seq <= r.issued {
		return invalid
	}
	r.issued = t.seq
	if t.lease == inboxLease {
		return r.eventInbox(m, t, size)
	}
	var slot *instance
	var s Service
	var name *string
	var handler func(*Ctx, string, json.RawMessage) (any, error)
	for _, i := range r.mounted {
		if i.offer.Lease == t.lease {
			slot, s, name, handler = i, i.plugin.Provide, i.offer.Key.Name, i.handler.Handle
			break
		}
		if i.publisher != nil && i.references.Lease == t.lease {
			slot, s, handler = i, referenceOffer(), i.publisher.handle
			break
		}
	}
	if slot == nil {
		return r.answer(m, t, nil, "revoked", false)
	}
	arity, ok := s.Methods[m.Method]
	var major, minor uint16
	if _, err := fmt.Sscanf(m.Version, "%d.%d", &major, &minor); err != nil || m.Version != fmt.Sprintf("%d.%d", major, minor) ||
		s.Major != major || minor > s.Minor || s.Key != m.Key || !reflect.DeepEqual(m.Name, name) || !ok {
		return r.answer(m, t, nil, "revoked", false)
	}
	var many []json.RawMessage
	if m.Payload == nil || (arity == 0 && string(m.Payload) != "null") ||
		(arity > 1 && (json.Unmarshal(m.Payload, &many) != nil || len(many) != int(arity))) {
		return r.answer(m, t, nil, "invalid_arguments", false)
	}
	return r.admit(m, t, size, slot, "", nil, func(c *Ctx) (any, error) {
		return handler(c, m.Method, m.Payload)
	})
}

func (r *runtime) admit(m message, t ticket, size int, slot *instance, token string,
	step *continuation, run func(*Ctx) (any, error)) error {
	deadline := time.Now().Add(30 * time.Second)
	if m.Deadline != nil && time.UnixMilli(*m.Deadline).Before(deadline) {
		deadline = time.UnixMilli(*m.Deadline)
	}
	if !time.Now().Before(deadline) {
		return r.answer(m, t, nil, "deadline", false)
	}
	r.mu.Lock()
	if _, exists := r.calls[m.RequestID]; exists {
		r.mu.Unlock()
		return invalid
	}
	if len(r.calls) >= callLimit || r.queued+size > byteLimit {
		r.mu.Unlock()
		return r.answer(m, t, nil, "queue_full", false)
	}
	if step != nil && (r.events.steps[token] != step || step.stop != nil) {
		r.mu.Unlock()
		return r.answer(m, t, nil, "revoked", false)
	}
	ctx, stop := context.WithDeadline(context.Background(), deadline)
	if step != nil {
		step.stop = stop
	}
	r.calls[m.RequestID] = active{t, stop}
	r.queued += size
	r.mu.Unlock()
	if slot != nil {
		slot.mu.Lock()
		slot.calls++
		slot.mu.Unlock()
	}
	r.jobs.Add(1)
	go func() {
		defer r.jobs.Done()
		if slot != nil {
			defer slot.release(false)
		}
		value, failure := invoke(&Ctx{ctx, m, slot, r}, run)
		stop()
		r.mu.Lock()
		delete(r.calls, m.RequestID)
		r.queued -= size
		r.mu.Unlock()
		_ = r.answer(m, t, value, failure, true)
	}()
	return nil
}
func (r *runtime) handle(tag byte, n, lease uint64, data []byte) error {
	var m message
	if json.Unmarshal(data, &m) != nil || m.identity != r.remote || m.ProtocolVersion != "0.1" ||
		!valid(m.RequestID) || m.RequestID == m.ParentRequestID || m.Kind != []string{"request", "response", "cancel"}[tag-request] {
		return invalid
	}
	t := ticket{n, lease, m.Version}
	if tag == request {
		return r.serve(m, t, len(data)+17)
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	if tag == response {
		if p, ok := r.pending[m.RequestID]; ok {
			if t != p.ticket {
				return invalid
			}
			select {
			case p.reply <- m:
			default:
				return invalid
			}
		}
	} else if a, ok := r.calls[m.RequestID]; ok {
		if t != a.ticket {
			return invalid
		}
		a.stop()
	}
	return nil
}

func (r *runtime) read(reader io.Reader) error {
	var head [21]byte
	for {
		if _, err := io.ReadFull(reader, head[:]); err != nil {
			return err
		}
		size := int(binary.BigEndian.Uint32(head[:4]))
		tag, n, lease := head[4], binary.BigEndian.Uint64(head[5:13]), binary.BigEndian.Uint64(head[13:])
		if size < 17 || size > r.max || (tag >= request && tag <= cancel) != (lease > 0) {
			return invalid
		}
		body := make([]byte, size-17)
		if _, err := io.ReadFull(reader, body); err != nil {
			return err
		}
		if r.remote.Revision == 0 {
			var h struct {
				Protocol, Sender, Recipient, Scope string
				Epoch                              uint64
				MaxFrame                           int
			}
			if tag != hello || n != 0 || size > 4096 || json.Unmarshal(body, &h) != nil || h.Protocol != "bridge/1" ||
				h.Sender != r.Peer || h.Recipient != r.ID || !valid(h.Scope) || h.Epoch == 0 || h.MaxFrame < 1024 {
				return invalid
			}
			r.remote = identity{r.Peer, h.Scope, h.Epoch}
			r.max = min(r.max, h.MaxFrame)
			if err := r.advertise(); err != nil {
				return err
			}
			continue
		}
		if n == 0 {
			return invalid
		}
		var err error
		switch tag {
		case ping:
			if len(body) > 0 {
				return invalid
			}
			err = r.write(pong, n, 0, nil)
		case finish:
			if n != 1 || len(body) > 0 {
				return invalid
			}
			return r.write(finish, 1, 0, nil)
		case request, response, cancel:
			err = r.handle(tag, n, lease, body)
		case notify:
			err = r.notification(n, body)
		default:
			err = r.control(tag, n, body)
		}
		if err != nil {
			return err
		}
	}
}

// Serve one authenticated stream. The caller owns authentication, I/O
// deadlines and closing the stream. No paths or shell commands cross it.
func Serve(reader io.Reader, writer io.Writer, config Config) error {
	if config.ID == config.Peer || !valid(config.ID) || !valid(config.Scope) || !valid(config.Peer) {
		return invalid
	}
	r := &runtime{Config: config, writer: writer, max: frameLimit, done: make(chan struct{}),
		aliases: []string{}, pending: map[string]pending{}, calls: map[string]active{}, mounted: map[string]*instance{}}
	known := map[address]bool{}
	for alias, p := range config.Plugins {
		if !valid(alias) || p.Activate == nil {
			return invalid
		}
		s := p.Provide
		if s.Key != "" || s.Name != "" || s.Major != 0 || s.Minor != 0 || len(s.Methods) != 0 {
			if !s.valid() || s.Key == inboxKey || known[s.address()] {
				return invalid
			}
			known[s.address()] = true
		} else if len(p.SendEvents)+len(p.ReceiveEvents) == 0 {
			return invalid
		}
		if n := p.ReferenceCapacity; n != 0 {
			addr := referenceOffer().address()
			if n < 1 || n > 65536 || s.Key == "" || known[addr] {
				return invalid
			}
			known[addr] = true
		}
		for _, dep := range p.Inject {
			if !dep.valid() || dep.Key == inboxKey {
				return invalid
			}
		}
		r.aliases = append(r.aliases, alias)
	}
	if err := r.eventGrants(); err != nil {
		return err
	}
	sort.Strings(r.aliases)
	if err := r.write(hello, 0, 0, jsonMap{"protocol": "bridge/1", "sender": r.ID, "recipient": r.Peer,
		"scope": r.Scope, "epoch": 1, "maxFrame": r.max}); err != nil {
		return err
	}
	err := r.read(reader)
	close(r.done)
	r.mu.Lock()
	for _, a := range r.calls {
		a.stop()
	}
	r.mu.Unlock()
	// Stop detached work on link loss without changing the handler drain order.
	for _, i := range r.mounted {
		if i.publisher != nil {
			i.publisher.close()
		}
	}
	r.jobs.Wait()
	for _, i := range r.mounted {
		i.release(true)
	}
	return err
}

func Stdio(plugins map[string]Plugin) error {
	return Serve(os.Stdin, os.Stdout, Config{ID: os.Getenv("BRIDGE_ID"), Peer: os.Getenv("BRIDGE_PEER"),
		Scope: os.Getenv("BRIDGE_SCOPE"), Plugins: plugins})
}
