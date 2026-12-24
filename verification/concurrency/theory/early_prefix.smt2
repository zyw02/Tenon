;; Two-deadline online selection on a frozen cohort, with k hot jobs in
;; the early stage. All symbols are integers, no sampled batch sizes.
(set-logic QF_NIA)
(set-option :timeout 3000)
(declare-const g Int)
(declare-const c Int)
(declare-const l Int)
(declare-const k Int)
(declare-const j Int)
(declare-const done Int)
(assert (and (> g c) (> c 0) (>= l j) (> j 0)
             (<= 0 done k) (<= k (* l c))))
;; At grant j's wave, a hot head currently needed by the deadline can
;; never be hidden by pacing. done < ceil(j*k/l) iff done*l < j*k.
(echo "urgent_hot_head_is_due")
(push)
(assert (> (- k done) (* (- l j) c)))
(check-sat)
(assert (>= (* done l) (* j k)))
(check-sat)
(pop)

;; If an early prefix actually excludes a tail, either it fills the
;; host together with the other lanes or it fills the local cap every wave.
(declare-const m Int)
(declare-const q Int)
(echo "prefix_is_tight_at_host_or_local_limit")
(push)
(assert (and (> q k) (> m 0) (<= (+ k m) (* l g))
             (= k (ite (< (* c l) (- (* g l) m)) (* c l) (- (* g l) m)))))
(check-sat)
(assert (and (< k (* c l)) (< (+ m k) (* g l))))
(check-sat)
(pop)

;; With a host-tight prefix, a grant to the excluded tail is unnecessary
;; until all early work has run. x grants consumed so far this wave. If every
;; early target were exhausted or at its local limit, the initial backlog
;; for this wave would have been at most r*x (sum of per-target bounds).
(echo "no_stranded_slot_in_a_full_prefix")
(push)
(declare-const r Int)
(declare-const x Int)
(declare-const backlog Int)
(assert (and (> r 0) (>= x 0) (= backlog (* r g)) (<= backlog (* r x))))
(check-sat)
(assert (< x g))
(check-sat)
(pop)

(echo "local_tight_prefix_cannot_be_exhausted_early")
(push)
(assert (and (= k (* c l)) (= done k) (<= done (* c j))))
(check-sat)
(assert (or (< j l) (< done (* c j))))
(check-sat)
(pop)

;; For every L at or above the real crossing, rounding the hot time T
;; upwards costs less than B. Increasing L by one costs A >= B in the
;; max(T*B,L*A) score. Thus no later L can be an improvement.
(echo "integer_above_the_crossing_cannot_be_improved_by_waiting")
(push)
(declare-const a Int)
(declare-const b Int)
(declare-const t Int)
(declare-const next Int)
(assert (and (>= a b) (> b 0) (>= l b) (>= t a) (> next l)
             (or (= t a) (< (* (- t 1) b) (* l a)))))
(check-sat)
(assert (<= (* next a) (ite (> (* t b) (* l a)) (* t b) (* l a))))
(check-sat)
(pop)

;; Independent cut for a percentile or any other completion count.
(echo "other_completion_count_requires_capacity_before_and_after_the_cut")
(push)
(declare-const by Int)
(declare-const early Int)
(declare-const finish Int)
(assert (and (>= by 0) (>= early 0) (>= finish l) (> q 0)
             (<= (+ by early) (* g l)) (<= (- q early) (* c (- finish l)))))
(check-sat)
(assert (> (+ by q) (+ (* c finish) (* (- g c) l))))
(check-sat)
(pop)
(exit)
