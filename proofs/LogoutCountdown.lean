/-
  Caelum: the logout prompt's countdown.
  Check: lean proofs/LogoutCountdown.lean
  (Lean 4.36.0, core only, no Mathlib, no `sorry`, no axioms).

  Model. Time is in whole milliseconds on the monotonic clock, measured
  from the moment the prompt opens. The countdown ends at `T` (30 000 ms in
  Plasma 6.8.4 and in Caelum). At time `x` the prompt shows

      shown T x = ceil ((T - x) / 1000)        (whole seconds left)

  and acts when that reaches 0. The shell wakes only to change the number:
  after a wake at `x` it sleeps until `nextWake T x`, the first instant the
  shown number drops.

  Code: `crates/caelum-shell/src/leave.rs`, `Countdown::shown`
  (= `shown`) and `Countdown::next_wake` (= `nextWake T x - x`).
-/

/-- Whole seconds shown at `x` ms: the ceiling of the time left. -/
def shown (T x : Nat) : Nat := (T - x + 999) / 1000

/-- When the shown number next drops, for a wake at `x < T`. -/
def nextWake (T x : Nat) : Nat := T - 1000 * (shown T x - 1)

/-! ## The prompt never acts early, and always acts at the deadline -/

/-- It shows 0 (and acts) exactly from the deadline on: never before `T`,
    and at every time from `T`. -/
theorem shown_zero_iff (T x : Nat) : shown T x = 0 ↔ T ≤ x := by
  unfold shown; omega

/-- It opens showing the whole timeout: 30 for 30 000 ms. -/
theorem shown_start (n : Nat) : shown (1000 * n) 0 = n := by
  unfold shown; omega

/-- The number only goes down as time passes. -/
theorem shown_antitone (T x y : Nat) (h : x ≤ y) : shown T y ≤ shown T x := by
  unfold shown; omega

/-! ## Plasma compatibility

Plasma's `Logout.qml` decrements `remainingTime` from 30 on a repeating
1000 ms timer and acts at 0. With ticks on time, after `k` ticks it shows
`n - k`; Caelum's ceiling shows the same number for the whole second
`[1000 k, 1000 (k + 1))`. -/

theorem matches_plasma (n k x : Nat) (hk : k < n)
    (hx : 1000 * k ≤ x ∧ x < 1000 * (k + 1)) :
    shown (1000 * n) x = n - k := by
  unfold shown; omega

/-! ## One wake per shown number, and no fewer

`nextWake` lies strictly after the wake and never past the deadline; the
number is constant until it and drops by exactly one at it. So waking any
later shows a stale number, and waking earlier changes nothing. -/

theorem wake_in_range (T x : Nat) (h : x < T) :
    x < nextWake T x ∧ nextWake T x ≤ T := by
  unfold nextWake shown; omega

/-- Before `nextWake` the number is the one already shown: an earlier wake
    would redraw nothing. -/
theorem shown_const_until_wake (T x y : Nat) (h : x < T) (hxy : x ≤ y)
    (hy : y < nextWake T x) : shown T y = shown T x := by
  unfold nextWake at hy; unfold shown at *; omega

/-- At `nextWake` the number drops by one: a later wake would leave the
    old number on screen. -/
theorem shown_drops_at_wake (T x : Nat) (h : x < T) :
    shown T (nextWake T x) + 1 = shown T x := by
  unfold nextWake shown; omega

/-- On time, from a whole second the next wake is the next whole second:
    the wakes are 1000, 2000, ..., T, i.e. `n` wakes for `n` seconds, one
    per shown number (29 changes and the action for 30 s). -/
theorem wake_on_time (n k : Nat) (hk : k < n) :
    nextWake (1000 * n) (1000 * k) = 1000 * (k + 1) := by
  unfold nextWake shown; omega

/-! ## Late wakes do not accumulate

A wake that comes `d` ms late recomputes from the deadline, so the next
wake is again the next change instant (or the deadline), never pushed back
by the lateness. Plasma's counter instead acts after 30 ticks, so each
late tick moves the action later (`plasma_fire`). -/

/-- A wake late by `d` (still before the deadline) schedules a wake that is
    never past the deadline: the action happens at most one wake's
    lateness after `T`. -/
theorem late_wake_not_past_deadline (T x d : Nat) (h : x + d < T) :
    nextWake T (x + d) ≤ T := by
  unfold nextWake shown; omega

/-- A late wake still lands on a change instant: what it schedules depends
    only on the deadline and the current time. -/
theorem late_wake_on_grid (n x : Nat) :
    nextWake (1000 * n) x % 1000 = 0 := by
  unfold nextWake shown; omega

/-- Plasma's tick-counting countdown acts when the tick lateness has been
    added up over every tick. -/
def plasmaFire : List Nat → Nat
  | [] => 0
  | d :: ds => 1000 + d + plasmaFire ds

def total : List Nat → Nat
  | [] => 0
  | d :: ds => d + total ds

theorem plasma_fire (ds : List Nat) :
    plasmaFire ds = 1000 * ds.length + total ds := by
  induction ds with
  | nil => rfl
  | cons d ds ih => simp only [plasmaFire, total, List.length_cons, ih]; omega

/-- With any late tick, Plasma acts later than its own deadline by the sum
    of the latenesses; with none, on time. -/
theorem plasma_late (ds : List Nat) (h : 0 < total ds) :
    1000 * ds.length < plasmaFire ds := by
  rw [plasma_fire]; omega

/-! ## Boundary

The ceiling matters: rounding down (`(T - x) / 1000`) would show 0 for the
last second while the action has not happened, and show 29 at the start. -/

def shownFloor (T x : Nat) : Nat := (T - x) / 1000

theorem floor_shows_zero_early : shownFloor 30000 29500 = 0 ∧ 29500 < 30000 := by
  decide

theorem floor_starts_low : shownFloor 30000 1 = 29 ∧ shown 30000 1 = 30 := by
  decide
