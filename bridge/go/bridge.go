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
	_ // notify: this endpoint advertises no event topics
	ping
	pong
	finish
)
const frameLimit = 1 << 20
const byteLimit = 8 << 20
const callLimit = 1024

var invalid = errors.New("invalid AIOS message")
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
	Provide Service
	Inject  []Service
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
	plugin  Plugin
	offer   offer
	input   json.RawMessage
	deps    []uint64
	handler Handler
	mu      sync.Mutex
	calls   int
	retired bool
}

func (i *instance) release(retire bool) {
	i.mu.Lock()
	if retire {
		i.retired = true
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
type message struct {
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
		if i == nil {
			continue
		}
		o := i.offer
		services = append(services, jsonMap{"key": jsonMap{"service": o.Key.Service, "major": o.Key.Major, "name": o.Key.Name},
			"minor": o.Minor, "lease": o.Lease, "methods": o.Methods, "path": []string{r.ID}})
	}
	r.revision++
	return r.write(catalog, r.revision, 0, jsonMap{"plugins": r.aliases, "services": services, "topics": []string{}})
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
		s := plugin.Provide
		k := key{Service: s.Key, Major: s.Major}
		if s.Name != "" {
			k.Name = &s.Name
		}
		r.lease++
		i := &instance{plugin: plugin, offer: offer{Key: k, Minor: s.Minor, Methods: s.Methods, Lease: r.lease},
			input: config, deps: deps, handler: h}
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
	var listing struct{ Services []offer }
	if json.Unmarshal(body, &listing) != nil || listing.Services == nil {
		return invalid
	}
	available := map[address]offer{}
	leases := map[uint64]bool{}
	high := r.high
	for _, o := range listing.Services {
		a := o.address()
		if o.Lease == 0 || available[a].Lease != 0 || leases[o.Lease] ||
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
// context and exposes just the services declared by Plugin.Inject.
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
	r := c.r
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
	r.send.Lock()
	if c.Err() != nil || r.closing {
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
	switch len(args) {
	case 0:
		body["payload"] = nil
	case 1:
		body["payload"] = args[0]
	default:
		body["payload"] = args
	}
	p := pending{ticket{n, lease, version}, make(chan message, 1)}
	r.mu.Lock()
	if len(r.pending) >= callLimit {
		r.mu.Unlock()
		r.send.Unlock()
		return nil, offline
	}
	r.pending[id] = p
	r.mu.Unlock()
	defer func() { r.mu.Lock(); delete(r.pending, id); r.mu.Unlock() }()
	err := r.frame(request, n, lease, body)
	r.send.Unlock()
	if err != nil {
		return nil, err
	}
	select {
	case reply := <-p.reply:
		if reply.Status != "ok" || reply.Payload == nil {
			return nil, errors.New("remote execution failed")
		}
		return reply.Payload, nil
	case <-c.Done():
		_ = r.write(cancel, n, lease, r.base("cancel", id, version))
		return nil, c.Err()
	case <-r.done:
		return nil, offline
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
		body["error"] = jsonMap{"code": code, "message": code, "started": started, "stage": stage}
	}
	return r.write(response, t.seq, t.lease, body)
}
func invoke(i *instance, c *Ctx, m message) (value any, failure string) {
	defer func() {
		if recover() != nil {
			value = nil
			failure = "panic"
		}
	}()
	if c.Err() != nil {
		return nil, "cancelled"
	}
	value, err := i.handler.Handle(c, m.Method, m.Payload)
	if err != nil {
		return nil, "execution"
	}
	return value, ""
}
func (r *runtime) serve(m message, t ticket, size int) error {
	if t.seq <= r.issued {
		return invalid
	}
	r.issued = t.seq
	var slot *instance
	for _, i := range r.mounted {
		if i.offer.Lease == t.lease {
			slot = i
			break
		}
	}
	if slot == nil {
		return r.answer(m, t, nil, "revoked", false)
	}
	s := slot.plugin.Provide
	arity, ok := s.Methods[m.Method]
	var major, minor uint16
	if _, err := fmt.Sscanf(m.Version, "%d.%d", &major, &minor); err != nil || m.Version != fmt.Sprintf("%d.%d", major, minor) ||
		s.Major != major || minor > s.Minor || s.Key != m.Key || !reflect.DeepEqual(m.Name, slot.offer.Key.Name) || !ok {
		return r.answer(m, t, nil, "revoked", false)
	}
	var many []json.RawMessage
	if m.Payload == nil || (arity == 0 && string(m.Payload) != "null") ||
		(arity > 1 && (json.Unmarshal(m.Payload, &many) != nil || len(many) != int(arity))) {
		return r.answer(m, t, nil, "invalid_arguments", false)
	}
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
	ctx, stop := context.WithDeadline(context.Background(), deadline)
	r.calls[m.RequestID] = active{t, stop}
	r.queued += size
	r.mu.Unlock()
	slot.mu.Lock()
	slot.calls++
	slot.mu.Unlock()
	r.jobs.Add(1)
	go func() {
		defer r.jobs.Done()
		defer slot.release(false)
		value, failure := invoke(slot, &Ctx{ctx, m, slot, r}, m)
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
			if tag != hello || n != 0 || size > 4096 || json.Unmarshal(body, &h) != nil || h.Protocol != "aios-bridge/1" ||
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
		if !valid(alias) || p.Activate == nil || !p.Provide.valid() || known[p.Provide.address()] {
			return invalid
		}
		known[p.Provide.address()] = true
		for _, dep := range p.Inject {
			if !dep.valid() {
				return invalid
			}
		}
		r.aliases = append(r.aliases, alias)
	}
	sort.Strings(r.aliases)
	if err := r.write(hello, 0, 0, jsonMap{"protocol": "aios-bridge/1", "sender": r.ID, "recipient": r.Peer,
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
	r.jobs.Wait()
	for _, i := range r.mounted {
		i.release(true)
	}
	return err
}

func Stdio(plugins map[string]Plugin) error {
	return Serve(os.Stdin, os.Stdout, Config{ID: os.Getenv("AIOS_BRIDGE_ID"), Peer: os.Getenv("AIOS_BRIDGE_PEER"),
		Scope: os.Getenv("AIOS_BRIDGE_SCOPE"), Plugins: plugins})
}
