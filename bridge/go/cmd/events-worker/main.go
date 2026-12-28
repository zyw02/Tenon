package main

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"reflect"
	"sync"

	bridge "git.xiling.dev/Tenon/kernel/bridge/go"
)

var (
	notice   = bridge.Event{Name: "python/notice", Mode: bridge.Emit, Major: 1}
	fan      = bridge.Event{Name: "python/fan", Mode: bridge.Parallel, Major: 1}
	serial   = bridge.Event{Name: "python/decision", Mode: bridge.Serial, Major: 1}
	bail     = bridge.Event{Name: "python/guard", Mode: bridge.Bail, Major: 1}
	policy   = bridge.Event{Name: "python/policy", Mode: bridge.Waterfall, Major: 1}
	audit    = bridge.Event{Name: "python/audit", Mode: bridge.Emit, Major: 1, Minor: 1}
	denied   = bridge.Event{Name: "python/ungranted", Mode: bridge.Emit, Major: 1}
	all      = []bridge.Event{notice, fan, serial, bail, policy}
	captured struct {
		sync.Mutex
		audits []string
	}
)

type fixture struct {
	color    string
	mu       sync.Mutex
	notices  []string
	parallel int
}

func activate(config json.RawMessage) (bridge.Handler, error) {
	var color string
	if json.Unmarshal(config, &color) != nil || (color != "blue" && color != "green") {
		return nil, errors.New("unknown fixture color")
	}
	return &fixture{color: color}, nil
}

func (*fixture) Close() {}

func (f *fixture) Handle(ctx *bridge.Ctx, method string, _ json.RawMessage) (any, error) {
	captured.Lock()
	reports := captured.audits
	captured.audits = nil
	captured.Unlock()
	if method != "verify" || !reflect.DeepEqual(reports, []string{f.color}) {
		return nil, fmt.Errorf("wrong event-only audit: %v", reports)
	}
	for _, p := range []struct {
		event   bridge.Event
		payload string
		result  string
	}{
		{serial, "python-null", "null"}, {serial, "python-false", "false"},
		{serial, "python-pass", ""}, {bail, "python-stop", "0"}, {bail, "python-pass", ""},
	} {
		dispatch := ctx.Serial
		if p.event.Mode == bridge.Bail {
			dispatch = ctx.Bail
		}
		result, err := dispatch(p.event, p.payload)
		if err != nil {
			return nil, err
		}
		if (p.result == "" && result != nil) ||
			(p.result != "" && (result == nil || string(result.Value.(json.RawMessage)) != p.result)) {
			return nil, fmt.Errorf("wrong decision for %s: %v", p.payload, result)
		}
	}
	for n := 0; n < 3; n++ {
		if err := ctx.Emit(notice, fmt.Sprintf("python-%d", n)); err != nil {
			return nil, err
		}
	}
	if err := ctx.Parallel(fan, "python"); err != nil {
		return nil, err
	}
	hits := 0
	terminal := func() (json.RawMessage, error) {
		hits++
		return json.Marshal("terminal")
	}
	for _, p := range []struct {
		payload, answer string
		hits            int
	}{
		{"python-veto", `"rust-veto"`, 0}, {"python-go", `"rust(terminal)"`, 1},
	} {
		result, err := ctx.Waterfall(policy, p.payload, terminal)
		if err != nil || string(result) != p.answer || hits != p.hits {
			return nil, fmt.Errorf("wrong waterfall result: %s, count %d, %v", result, hits, err)
		}
	}
	if err := ctx.Emit(denied, ""); err == nil {
		return nil, errors.New("sent an undeclared event")
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	return []any{append([]string(nil), f.notices...), f.parallel}, nil
}

func (f *fixture) HandleEvent(_ *bridge.Ctx, event bridge.Event, raw json.RawMessage, next bridge.Next) (any, error) {
	var payload string
	if err := json.Unmarshal(raw, &payload); err != nil {
		return nil, err
	}
	switch event {
	case audit:
		if payload != f.color {
			return nil, fmt.Errorf("audit belongs to the wrong instance: %s", payload)
		}
		captured.Lock()
		captured.audits = append(captured.audits, payload)
		captured.Unlock()
	case notice:
		f.mu.Lock()
		f.notices = append(f.notices, payload)
		f.mu.Unlock()
	case fan:
		if payload != "rust" {
			return nil, fmt.Errorf("wrong fan payload: %s", payload)
		}
		f.mu.Lock()
		f.parallel++
		f.mu.Unlock()
	case serial:
		switch payload {
		case "rust-null":
			return bridge.Stop{Value: nil}, nil
		case "rust-false":
			return bridge.Stop{Value: false}, nil
		}
	case bail:
		if payload == "rust-stop" {
			return bridge.Stop{Value: 0}, nil
		}
	case policy:
		if payload == "rust-veto" {
			return "python-veto", nil
		}
		raw, err := next()
		if err != nil {
			return nil, err
		}
		if _, err := next(); err == nil {
			return nil, errors.New("continuation ran a second time")
		}
		var answer string
		if err := json.Unmarshal(raw, &answer); err != nil {
			return nil, err
		}
		return fmt.Sprintf("%s(%s)", f.color, answer), nil
	}
	return nil, nil
}

func main() {
	if err := bridge.Stdio(map[string]bridge.Plugin{
		"audit": {Activate: activate, ReceiveEvents: []bridge.Event{audit}},
		"fixture": {
			Provide:  bridge.Service{Key: "python.check", Major: 1, Methods: map[string]uint8{"verify": 0}},
			Activate: activate, SendEvents: all, ReceiveEvents: all,
		},
	}); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
