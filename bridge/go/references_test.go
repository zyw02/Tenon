package bridge

import (
	"context"
	"encoding/json"
	"testing"
	"time"
)

func TestReferenceValidation(t *testing.T) {
	good := []any{0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0}
	for _, invalid := range []any{good[:15], append(good, 1), append(good[:15], nil), "AAAAAAAAAAAAAAAAAAAAAA=="} {
		data, err := json.Marshal(jsonMap{"identity": token{}, "grant": invalid})
		if err != nil || json.Unmarshal(data, new(Reference)) == nil {
			t.Fatal("malformed token accepted")
		}
	}
}

func TestReservationBoundAndExpiry(t *testing.T) {
	p := newPublisher(2)
	defer p.close()
	ref, err := p.Function(func(_ *Ctx, v json.RawMessage) (any, error) { return v, nil })
	if err != nil {
		t.Fatal(err)
	}
	change := func(method string, ref Reference) any {
		v, err := p.change(method, ref.h)
		if err != nil {
			t.Fatal(method, err)
		}
		return v
	}
	child := change("reserve", ref).(Reference)
	if _, err := p.change("retain", child.h); err == nil {
		t.Fatal("unclaimed child retained")
	}
	if _, err := p.change("retain", ref.h); err == nil {
		t.Fatal("capacity exceeded")
	}
	if change("reap_reservation", child) != false {
		t.Fatal("reaped live reservation")
	}
	g := p.grants[child.h.Grant]
	g.until = time.Now().Add(-time.Second)
	p.grants[child.h.Grant] = g
	if change("reap_reservation", child) != true {
		t.Fatal("expired reservation retained")
	}
	if _, err := p.change("claim", child.h); err == nil {
		t.Fatal("claimed expired child")
	}
	child = change("reserve", ref).(Reference)
	change("release", ref)
	if _, err := p.change("claim", child.h); err == nil {
		t.Fatal("claimed child after release")
	}
	if len(p.grants) != 0 {
		t.Fatal("leaked grants")
	}
}

func TestFutureCancellation(t *testing.T) {
	p := newPublisher(2)
	started, done := make(chan struct{}), make(chan struct{})
	r, err := p.Future(5*time.Second, func(ctx context.Context) (any, error) {
		close(started)
		<-ctx.Done()
		close(done)
		return nil, ctx.Err()
	})
	if err != nil {
		t.Fatal(err)
	}
	<-started
	ctx, stop := context.WithCancel(context.Background())
	stop()
	raw, err := json.Marshal([]any{r, "Await"})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := p.handle(&Ctx{Context: ctx}, "invoke", raw); err != context.Canceled {
		t.Fatal("expected cancelled waiter")
	}
	copy, err := p.change("retain", r.h)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := p.change("release", r.h); err != nil {
		t.Fatal(err)
	}
	select {
	case <-done:
		t.Fatal("retained future cancelled")
	default:
	}
	if _, err := p.change("release", copy.(Reference).h); err != nil {
		t.Fatal(err)
	}
	select {
	case <-done:
	case <-time.After(time.Second):
		t.Fatal("work survived last release")
	}
	p.close()
	if _, err := p.Function(func(*Ctx, json.RawMessage) (any, error) { return nil, nil }); err == nil {
		t.Fatal("retired publisher accepted grant")
	}
}

func TestFutureSharesSnapshot(t *testing.T) {
	p := newPublisher(2)
	r, err := p.Future(time.Second, func(context.Context) (any, error) { return []any{false, 0, nil}, nil })
	if err != nil {
		t.Fatal(err)
	}
	raw, err := json.Marshal([]any{r, "Await"})
	if err != nil {
		t.Fatal(err)
	}
	for i := 0; i < 2; i++ {
		v, err := p.handle(&Ctx{Context: context.Background()}, "invoke", raw)
		if err != nil || string(v.(json.RawMessage)) != "[false,0,null]" {
			t.Fatal("wrong settlement")
		}
	}
	if p.buffered != len("[false,0,null]") {
		t.Fatal("wrong cache charge")
	}
	p.close()
	if p.buffered != 0 {
		t.Fatal("cached after close")
	}
}
