/-
  Commit timing (wp_commit_timing_v1) for caelum-comp (CT1–CT7).

  Core Lean 4 only (checked with Lean 4.36.0):
      lean proofs/CommitTiming.lean
  Times are natural numbers in one unit (the program uses `Duration`,
  integer nanoseconds), counted from the last vblank, so the vblank grid
  is `0, P, 2P, …` with period `P > 0`. A client's target is `d`.
-/

namespace CommitTiming

/-! ## CT1. The vblank to aim at

The protocol: present "as closely as possible to, but not before" the
target. On a fixed grid that is the first grid point at or after `d`. -/

/-- The first vblank at or after `d`. -/
def vstar (P d : Nat) : Nat := P * ((d + P - 1) / P)

theorem vstar_ge (P d : Nat) (hP : 0 < P) : d ≤ vstar P d := by
  have hd := Nat.div_add_mod (d + P - 1) P
  have hm := Nat.mod_lt (d + P - 1) hP
  unfold vstar
  omega

theorem vstar_lt (P d : Nat) (hP : 0 < P) : vstar P d < d + P := by
  have hd := Nat.div_add_mod (d + P - 1) P
  unfold vstar
  omega

/-- `vstar` is a grid point. -/
theorem vstar_on_grid (P d : Nat) : ∃ k, vstar P d = P * k := ⟨_, rfl⟩

/-- No grid point at or after `d` comes before `vstar`: it is the
closest presentation that is not before the target. -/
theorem vstar_least (P d k : Nat) (hP : 0 < P) (h : d ≤ P * k) : vstar P d ≤ P * k := by
  unfold vstar
  have hq : (d + P - 1) / P ≤ k := by
    apply (Nat.div_le_iff_le_mul_add_pred hP).2
    omega
  exact Nat.mul_le_mul_left P hq

/-! ## CT2. KWin 6.8's rule is one period late on the grid

KWin's render loop (v6.8.4 `renderloop.cpp`, `scheduleRepaint`) aims at
`floor((d − last)/P) + 1` flips after the last one: the first grid point
strictly after `d`. -/

def kwinTarget (P d : Nat) : Nat := P * (d / P + 1)

theorem kwin_after (P d : Nat) (hP : 0 < P) : d < kwinTarget P d := by
  have hd := Nat.div_add_mod d P
  have hm := Nat.mod_lt d hP
  unfold kwinTarget
  rw [Nat.mul_add, Nat.mul_one]
  omega

/-- Off the grid both rules pick the same vblank. -/
theorem kwin_eq_off_grid (P d : Nat) (hP : 0 < P) (h : d % P ≠ 0) :
    kwinTarget P d = vstar P d := by
  have hd := Nat.div_add_mod d P
  have hm := Nat.mod_lt d hP
  -- (d + P − 1) / P = d / P + 1 when d % P ≥ 1
  have hq : (d + P - 1) / P = d / P + 1 := by
    have e : d + P - 1 = (d % P - 1) + P * (d / P + 1) := by
      rw [Nat.mul_add, Nat.mul_one]; omega
    rw [e, Nat.add_mul_div_left _ _ hP, Nat.div_eq_of_lt (by omega)]
    omega
  unfold kwinTarget vstar
  rw [hq]

/-- On a grid point KWin presents one whole period after the target,
which `vstar` hits exactly. -/
theorem kwin_late_on_grid (P d : Nat) (hP : 0 < P) (h : d % P = 0) :
    kwinTarget P d = vstar P d + P ∧ vstar P d = d := by
  have hd := Nat.div_add_mod d P
  have hq : (d + P - 1) / P = d / P := by
    have e : d + P - 1 = (P - 1) + P * (d / P) := by omega
    rw [e, Nat.add_mul_div_left _ _ hP, Nat.div_eq_of_lt (by omega)]
    omega
  unfold kwinTarget vstar
  rw [hq, Nat.mul_add, Nat.mul_one]
  omega

/-! ## CT3. Releasing a timed update early is safe

Caelum releases a timed update at a wall time `w` before the frame that
shows it starts. Content applied at `w` reaches the screen at a grid
point strictly after `w` (the frame composing it starts after `w`, and a
page flip latches at a vblank after its commit). So every update with
target `≤ nextAfter w` may be released at `w`. -/

/-- The first vblank strictly after `w`. -/
def nextAfter (P w : Nat) : Nat := P * (w / P + 1)

theorem nextAfter_gt (P w : Nat) (hP : 0 < P) : w < nextAfter P w :=
  kwin_after P w hP

/-- `nextAfter w` is the earliest grid point after `w`. -/
theorem nextAfter_least (P w k : Nat) (hP : 0 < P) (h : w < P * k) : nextAfter P w ≤ P * k := by
  unfold nextAfter
  have hq : w / P < k := (Nat.div_lt_iff_lt_mul hP).2 (by rw [Nat.mul_comm]; exact h)
  exact Nat.mul_le_mul_left P (by omega)

/-- Not before the target: content released at `w` with
`d ≤ nextAfter w` is shown at a grid point `g > w`, so `d ≤ g`. -/
theorem release_not_before (P w d k : Nat) (hP : 0 < P) (hd : d ≤ nextAfter P w)
    (hg : w < P * k) : d ≤ P * k :=
  Nat.le_trans hd (nextAfter_least P w k hP hg)

/-- Inside the window `(vstar − P, vstar)` the latch is exactly `vstar`:
a release there loses nothing against releasing at the frame start. -/
theorem latch_in_window (P d w : Nat) (hP : 0 < P) (h1 : vstar P d < w + P)
    (h2 : w < vstar P d) : nextAfter P w = vstar P d := by
  obtain ⟨k, hk⟩ := vstar_on_grid P d
  have le := nextAfter_least P w k hP (by omega)
  have gt := nextAfter_gt P w hP
  -- nextAfter w = P * m with m ≤ k, and P * m > w > P * k − P, so m = k.
  unfold nextAfter at le gt ⊢
  have hm : w / P + 1 ≤ k := by
    rcases Nat.lt_or_ge (w / P + 1) (k + 1) with h | h
    · omega
    · have := Nat.mul_le_mul_left P h
      rw [Nat.mul_add, Nat.mul_one] at this
      omega
  have hk' : k ≤ w / P + 1 := by
    rcases Nat.lt_or_ge (w / P + 1) k with h | h
    · have := Nat.mul_le_mul_left P (show w / P + 1 + 1 ≤ k by omega)
      have hd := Nat.div_add_mod w P
      have hmod := Nat.mod_lt w hP
      rw [Nat.mul_add, Nat.mul_add, Nat.mul_one] at this
      omega
    · exact h
  rw [hk, show w / P + 1 = k by omega]

/-! ## CT4. The release time

For a target `d` on an output with grid `P`, composition bound `r̂` and
lead `L` (time to apply the update), Caelum releases at
`w = max(now, vstar − (r̂ + L), vstar − P + ε)`. -/

def releaseAt (P r L ε now v : Nat) : Nat := max now (max (v - (r + L)) (v + ε - P))

/-- While `vstar` is still ahead (`now < v`) and the bounds are sane
(`0 < r + L`, `0 < ε < P`), the release falls in the window of CT3, so
its latch is `v` itself: the update is shown at `vstar`, never before. -/
theorem release_in_window (P r L ε now d : Nat) (hrl : 0 < r + L)
    (he : 0 < ε) (heP : ε < P) (hnow : now < vstar P d) :
    vstar P d < releaseAt P r L ε now (vstar P d) + P ∧
    releaseAt P r L ε now (vstar P d) < vstar P d := by
  unfold releaseAt
  constructor
  · have : vstar P d + ε - P ≤ max (vstar P d - (r + L)) (vstar P d + ε - P) := Nat.le_max_right _ _
    have := Nat.le_trans this (Nat.le_max_right now _)
    omega
  · apply Nat.max_lt.2
    refine ⟨hnow, Nat.max_lt.2 ⟨by omega, by omega⟩⟩

theorem release_latch (P r L ε now d : Nat) (hP : 0 < P) (hrl : 0 < r + L)
    (he : 0 < ε) (heP : ε < P) (hnow : now < vstar P d) :
    nextAfter P (releaseAt P r L ε now (vstar P d)) = vstar P d := by
  obtain ⟨h1, h2⟩ := release_in_window P r L ε now d hrl he heP hnow
  exact latch_in_window P d _ hP h1 h2

/-- When the release is not held back by `now` or by the previous
vblank, the frame for `vstar` (started at `vstar − r̂`) still has `L`
in hand to apply the update first. -/
theorem release_leaves_lead (P r L ε now v : Nat) (hv : r + L ≤ v)
    (h1 : now ≤ v - (r + L)) (h2 : v + ε - P ≤ v - (r + L)) :
    releaseAt P r L ε now v + L + r = v := by
  unfold releaseAt
  rw [Nat.max_eq_left h2, Nat.max_eq_right h1]
  omega

/-! ## CT5. No busy loop

After a release at `now` with latch `θ = nextAfter now`, every target
left on the surface is `> θ`. Its next release is in the future, so the
wake-up handler re-arms a timer instead of spinning. -/

theorem next_release_future (P r L ε now d2 : Nat) (hP : 0 < P)
    (hd2 : nextAfter P now < d2) :
    now < releaseAt P r L ε now (vstar P d2) := by
  suffices h : now < vstar P d2 + ε - P by
    unfold releaseAt
    exact Nat.lt_of_lt_of_le h (Nat.le_trans (Nat.le_max_right _ _) (Nat.le_max_right _ _))
  -- vstar d2 is a grid point above the grid point nextAfter now, so at
  -- least one period above it.
  obtain ⟨k, hk⟩ := vstar_on_grid P d2
  have hge := vstar_ge P d2 hP
  have hd := Nat.div_add_mod now P
  have hm := Nat.mod_lt now hP
  unfold nextAfter at hd2
  rw [hk] at hge ⊢
  have hlt : P * (now / P + 1) < P * k := Nat.lt_of_lt_of_le hd2 hge
  have hq : now / P + 1 < k := Nat.lt_of_mul_lt_mul_left hlt
  have := Nat.mul_le_mul_left P (show now / P + 2 ≤ k by omega)
  rw [Nat.mul_add] at this
  omega

/-! ## CT6. Without a grid (VRR, tearing, unknown phase)

The flip happens when the frame is done, at some `f ≥ w`. Releasing at
`w = max(now, d)` with latch `w` is then never before the target, and
the only lateness is the composition itself. -/

theorem free_release_not_before (now d f : Nat) (hf : max now d ≤ f) : d ≤ f :=
  Nat.le_trans (Nat.le_max_right now d) hf

/-! ## CT7. Hidden surfaces are rate-limited

A surface shown nowhere has its timed updates released at
`max(target, previous release + H)`. Consecutive releases are `H`
apart, so a window of length `W` holds at most `W/H + 1` of them,
whatever targets the client sends (H = 1/30 s: 30 a second, KWin's
fifo fallback floor). -/

theorem hidden_spread (r : Nat → Nat) (H : Nat) (h : ∀ i, r i + H ≤ r (i + 1)) :
    ∀ n, r 0 + n * H ≤ r n := by
  intro n
  induction n with
  | zero => simp
  | succ k ih =>
    have := h k
    rw [Nat.succ_mul]
    omega

theorem hidden_count_bound (r : Nat → Nat) (H a W n : Nat) (h : ∀ i, r i + H ≤ r (i + 1))
    (h0 : a ≤ r 0) (hn : r n ≤ a + W) : n * H ≤ W := by
  have := hidden_spread r H h n
  omega

/-- And no hidden release comes before its target. -/
theorem hidden_not_before (d prev H : Nat) : d ≤ max d (prev + H) := Nat.le_max_left _ _

end CommitTiming

#print axioms CommitTiming.vstar_least
#print axioms CommitTiming.kwin_eq_off_grid
#print axioms CommitTiming.kwin_late_on_grid
#print axioms CommitTiming.release_not_before
#print axioms CommitTiming.latch_in_window
#print axioms CommitTiming.release_latch
#print axioms CommitTiming.release_leaves_lead
#print axioms CommitTiming.next_release_future
#print axioms CommitTiming.free_release_not_before
#print axioms CommitTiming.hidden_count_bound
