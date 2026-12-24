; Symbolic mathematical obligations, independent of the AIOS implementation.
; Each block checks that its assumptions are consistent (sat), then asks for
; a counterexample (unsat). Free constants range over all integers allowed
; by the assumptions. No experiment, traffic generator, or plugin is invoked.
(set-logic QF_NIA)
(set-option :timeout 2000)
(define-fun lo ((a Int) (b Int)) Int (ite (< a b) a b))
(define-fun hi ((a Int) (b Int)) Int (ite (> a b) a b))
(define-fun need ((q Int) (c Int) (r Int)) Int (hi 0 (- q (* (- r 1) c))))
(define-fun room ((q Int) (c Int)) Int (lo q c))
(declare-const q Int)
(declare-const c Int)
(declare-const r Int)
(declare-const x Int)
(declare-const y Int)
(declare-const z Int)
(declare-const t Int)
(declare-const g Int)
(define-fun valid () Bool (and (> r 0) (> c 0) (<= 0 q) (<= q (* r c))))

(echo "leaf_interval")
(push)
(assert valid)
(check-sat)
(assert (not (and (<= (* r (need q c r)) q)
                  (<= q (* r (room q c)))
                  (<= (need q c r) (room q c)))))
(check-sat)
(pop)

; x and y are sums of child minima and maxima. This scales Q/r to integers.
(echo "parent_interval")
(push)
(assert valid)
(assert (and (<= 0 x) (<= (* r x) q) (<= q (* r y))))
(define-fun m () Int (hi x (need q c r)))
(define-fun big () Int (lo y (room q c)))
(check-sat)
(assert (not (and (<= (* r m) q) (<= q (* r big)) (<= m big))))
(check-sat)
(pop)

; Split any integer assignment across two children. Repeating this split
; gives a constructive distribution for any finite number of children.
(echo "integer_split")
(push)
(declare-const a Int)
(declare-const b Int)
(declare-const d Int)
(declare-const e Int)
(assert (and (<= 0 a b) (<= 0 d e) (<= (+ a d) x (+ b e))))
(define-fun first () Int (hi a (- x e)))
(check-sat)
(assert (not (and (<= a first b) (<= d (- x first) e))))
(check-sat)
(pop)

(echo "minimum_necessary_and_sufficient")
(push)
(assert valid)
(assert (<= 0 x (room q c)))
(check-sat)
(assert (not (= (>= x (need q c r)) (<= (- q x) (* (- r 1) c)))))
(check-sat)
(pop)

; Raising the minimum on one leaf to one introduces < r extra scaled
; units. The strict slack survives an arbitrary number of ancestors.
(echo "fair_leaf")
(push)
(assert valid)
(assert (> q 0))
(define-fun m () Int (hi 1 (need q c r)))
(check-sat)
(assert (not (and (< (* r m) (+ q r)) (<= m (room q c)))))
(check-sat)
(pop)

(echo "fair_parent")
(push)
(assert valid)
(assert (and (<= 0 x) (< (* r x) (+ q r)) (<= q (* r y))))
(define-fun m () Int (hi x (need q c r)))
(check-sat)
(assert (not (and (< (* r m) (+ q r)) (<= m (lo y (room q c))))))
(check-sat)
(pop)

; Reducing a node's backlog and a required child's minimum by one
; preserves the remaining minimum. x=0 covers a discretionary child.
(echo "incremental_minimum")
(push)
(assert valid)
(assert (and (> q 0) (<= 0 x q)))
(check-sat)
(assert (not (= (hi (hi 0 (- x 1)) (need (- q 1) c r))
                (hi 0 (- (hi x (need q c r)) 1)))))
(check-sat)
(pop)

; For a circulation edge q/r already lies in the allowed integer interval.
; Any rounding between its two adjacent integers stays inside that interval.
(echo "rounding_interval")
(push)
(assert valid)
(assert (and (< (- q r) (* r x)) (< (* r x) (+ q r))))
(check-sat)
(assert (not (<= (need q c r) x (room q c))))
(check-sat)
(pop)

; A cyclic leg enters and another leaves at each vertex.
; d1,d2 encode orientation, +1 if the original arc follows the cycle.
(echo "rounding_cycle_local_balance")
(push)
(declare-const d1 Int)
(declare-const d2 Int)
(assert (and (or (= d1 1) (= d1 (- 1))) (or (= d2 1) (= d2 (- 1))) (> z 0)))
(check-sat)
(assert (not (= (- (* d1 (+ x (* d1 z))) (* d2 (+ y (* d2 z))))
                (- (* d1 x) (* d2 y)))))
(check-sat)
(pop)

; At clock t the previously stored intercept b and active count k
; change without rewriting accumulated service.
(echo "seat_time_update")
(push)
(declare-const k Int)
(declare-const b Int)
(declare-const delta Int)
(assert (and (>= t 0) (>= k 0) (or (= delta 1) (= delta (- 1))) (>= (+ k delta) 0)))
(check-sat)
(assert (not (= (+ b (* k t)) (+ (- b (* delta t)) (* (+ k delta) t)))))
(check-sat)
(pop)

; x and y are the two service readings at the last award to A.
; z is A's cumulative increase since then. B's reading cannot decrease.
(echo "bounded_service_gap")
(push)
(assert (and (> c 0) (> t 0) (<= 0 x y q) (<= 0 z (* c t))))
(check-sat)
(assert (> (- (+ x z) q) (* c t)))
(check-sat)
(pop)


; One serial target has 250 independent unit jobs, fifteen others have
; 50 each. Root capacity is four. Prefix formulas count full rounds.
; Under round robin the first group contains A and 3 of the 15 others.
(define-fun rr ((n Int) (j Int)) Int (div (+ (lo n 200) (- 3 j)) 4))
(define-fun rrA ((n Int)) Int (+ (rr n 0) (hi 0 (- n 200))))
(define-fun old ((n Int)) Int
   (+ (rrA n) (* 3 (rr n 0)) (* 4 (+ (rr n 1) (rr n 2) (rr n 3)))))
; In the new schedule A runs in every round, the other three places
; rotate across five disjoint groups of three targets.
(define-fun visits ((n Int) (j Int)) Int (div (+ n (- 4 j)) 5))
(define-fun fresh ((n Int)) Int
   (+ n (* 3 (+ (visits n 0) (visits n 1) (visits n 2) (visits n 3) (visits n 4)))))

(echo "round_robin_prefix_and_step")
(push)
(assert (and (<= 0 t) (< t 400) (<= 0 g 3)))
(check-sat)
(assert (not (and
    (= (rr 0 g) 0) (= (rr 400 g) 50) (= (rrA 400) 250)
    (<= 0 (rr t g) 50) (<= 0 (rrA t) 250)
    (= (- (rr (+ t 1) g) (rr t g)) (ite (and (< t 200) (= (mod t 4) g)) 1 0))
    (= (- (rrA (+ t 1)) (rrA t)) (ite (or (>= t 200) (= (mod t 4) 0)) 1 0))
    (= (old t) (ite (<= t 200) (* 4 t) (+ 800 (- t 200))))
    (< (old t) 1000) (= (old 400) 1000))))
(check-sat)
(pop)

(echo "minimum_first_prefix_and_step")
(push)
(assert (and (<= 0 t) (< t 250) (<= 0 g 4)))
(check-sat)
(assert (not (and
    (= (visits 0 g) 0) (= (visits 250 g) 50)
    (<= 0 (visits t g) 50)
    (= (- (visits (+ t 1) g) (visits t g)) (ite (= (mod t 5) g) 1 0))
    (= (fresh t) (* 4 t)) (= (fresh 250) 1000) (< (fresh t) 1000)
    (< (* 4 t) 1000) (< t 250))))
(check-sat)
(pop)

(echo "completion_ranks_and_net_gain")
(push)
; t is an arbitrary positive job duration, x is additional critical-path
; overhead of the new plan. The upper bound 50t is a sufficient condition.
(assert (and (> t 0) (<= 0 x (* 50 t))))
(check-sat)
(assert (not (and
    (< (fresh 124) 500) (>= (fresh 125) 500) (< (old 124) 500) (>= (old 125) 500)
    (< (fresh 237) 950) (>= (fresh 238) 950) (< (old 349) 950) (>= (old 350) 950)
    (< (fresh 247) 990) (>= (fresh 248) 990) (< (old 389) 990) (>= (old 390) 990)
    (= (* 5 400 t) (* 8 250 t))
    (<= (* 4 (+ (* 250 t) x)) (* 3 400 t)))))
(check-sat)
(pop)

; A complete non-overlapping allocation for two independent families of
; caps. q=0,1 denotes either phase of a 2-round repeating pattern.
(define-fun ax ((phase Int)) Int phase)
(define-fun ay ((phase Int)) Int (- 1 phase))
(define-fun by ((phase Int)) Int phase)
(define-fun bz ((phase Int)) Int (- 1 phase))
(define-fun cx ((phase Int)) Int (- 1 phase))
(define-fun cz ((phase Int)) Int phase)
(define-fun dw ((phase Int)) Int 1)
(echo "two_sided_assignment")
(push)
(assert (or (= q 0) (= q 1)))
(check-sat)
(assert (not (and
    (= 1 (+ (ax q) (ay q))) (= 1 (+ (by q) (bz q))) (= 1 (+ (cx q) (cz q)))
    (= 1 (+ (ax q) (cx q))) (= 1 (+ (ay q) (by q))) (= 1 (+ (bz q) (cz q)))
    (= 1 (dw q))
    (= 4 (+ (ax q) (ay q) (by q) (bz q) (cx q) (cz q) (dw q)))
    (= 125 (* 125 (+ (ax 0) (ax 1)))) (= 125 (* 125 (+ (ay 0) (ay 1))))
    (= 125 (* 125 (+ (by 0) (by 1)))) (= 125 (* 125 (+ (bz 0) (bz 1))))
    (= 125 (* 125 (+ (cx 0) (cx 1)))) (= 125 (* 125 (+ (cz 0) (cz 1))))
    (= 250 (* 125 (+ (dw 0) (dw 1)))))))
(check-sat)
(pop)

; Y and C are disjoint: there is no C-to-Y work. A fixed greedy order
; blocks both for the first 125 slots, leaving at most 175 out of 300.
(echo "periodic_backlog_growth")
(push)
(assert (and (>= q 0) (>= r 0) (<= 0 x 175) (<= 0 y 175)))
(check-sat)
(assert (not (and
    (>= (+ (- (+ q 250) x) (- (+ r 250) y)) (+ q r 150))
    (<= (+ 250 50) 300)
    (<= (+ (* 250 11) (* 25 10)) (* 300 10)))))
(check-sat)
(pop)

; x completed, y of them long. At most 4 long jobs can be in flight.
(echo "mixed_round_robin_250")
(push)
(assert (and (<= 0 x 1000) (<= 0 y x) (>= y (- (div x 2) 4))
             (<= (+ x (* 9 y)) 1000)))
(check-sat)
(assert (> x 189))
(check-sat)
(pop)

; q is time on the short side, between 0 and 500. When that side is
; not fully started its lag is bounded by 4*10. At most 4 jobs are
; unfinished per side (a conservative relaxation).
(echo "mixed_fair_250")
(push)
(assert (and (<= 0 q 500) (<= 0 x 500) (<= 0 y 500)
             (or (>= x 496) (<= (- 1000 (* 2 q)) 40))
             (<= (- q x) 4)
             (<= (- 1000 q (* 10 y)) 40)))
(check-sat)
(assert (not (and (>= x 476) (>= y 44) (>= (+ x y) 520))))
(check-sat)
(pop)

; For rational alpha = x/y and beta = z/y,
; current <= k, next <= alpha*current + beta, k*(1-alpha) >= beta.
(echo "bounded_arrivals_induction")
(push)
(declare-const k Int)
(assert (and (>= x 0) (> y x) (>= z 0) (<= 0 q k) (>= t 0)
             (>= (* k (- y x)) z)
             (<= (* y t) (+ (* x q) z))))
(check-sat)
(assert (> t k))
(check-sat)
(pop)

; A serial target remains active for y time units. c=H-1 further slots,
; q units of other work, x <= z is the workload of the last other target.
; During t-x the latter was waiting, so all c slots were busy elsewhere.
(echo "arbitrary_lengths_dominant_serial_provider")
(push)
(assert (and (> c 0) (<= 0 x z) (<= x t) (<= 0 y)
             (>= q (+ (* c (- t x)) x))
             (<= (+ q (* (- c 1) z)) (* c y))))
(check-sat)
(assert (> t y))
(check-sat)
(pop)

; With durations in [10,11] time units, no lane can have started a
; 201st job strictly before t=2000. Four lanes cannot have started 801.
(echo "bounded_duration_first_800")
(push)
(declare-const a Int)
(declare-const b Int)
(declare-const d Int)
(declare-const e Int)
(assert (and (<= 0 t) (< t 2000)
             (>= a 0) (>= b 0) (>= d 0) (>= e 0)
             (<= (* 10 (- a 1)) t) (<= (* 10 (- b 1)) t)
             (<= (* 10 (- d 1)) t) (<= (* 10 (- e 1)) t)))
(check-sat)
(assert (>= (+ a b d e) 801))
(check-sat)
(pop)

; While a job is active each other lane has admitted at most two
; jobs since it began. Three would require two gaps of at least 10.
(echo "bounded_duration_no_early_skip")
(push)
(assert (and (<= 0 t 11)
             (>= x 0) (>= y 0) (>= z 0)
             (<= (* 10 (- x 1)) t) (<= (* 10 (- y 1)) t)
             (<= (* 10 (- z 1)) t)))
(check-sat)
(assert (>= (+ x y z) 15))
(check-sat)
(pop)

; A chain of n jobs with individual cost <= 11 ends by time 11*n.
; Check one induction step and the resulting relative time at n=250.
(echo "bounded_duration_chain")
(push)
(assert (and (<= 0 q 249) (<= 0 x (* 11 q)) (<= 10 y 11)
             (>= z (+ 2000 (* 200 10)))))
(check-sat)
(assert (not (and (<= (+ x y) (* 11 (+ q 1)))
                  (<= (* 16 250 11) (* 11 z))
                  (<= (* 4 (+ (* 250 11) 250)) (* 3 z)))))
(check-sat)
(pop)

; Generalized periodic family. Scale is any positive integer m. Each of
; two alternating assignments uses all four slots. Arrival period p and
; extra wall time e use the same units as one call.
(echo "periodic_stability_gap")
(push)
(declare-const m Int)
(declare-const p Int)
(declare-const e Int)
(assert (and (> m 0) (>= e 0) (<= (+ (* 2 m) e) p) (< p (* 3 m))
             (<= 0 x (- p m)) (<= 0 y (- p m))))
(check-sat)
(assert (not (and (<= (+ (* 2 m) e) p)
                  (>= (- (* 4 m) (+ x y)) (* 2 (- (* 3 m) p)))
                  (> (- (* 4 m) (+ x y)) 0))))
(check-sat)
(pop)
(exit)
