/-
  caelum-comp extra protocols: design proofs.

  Core Lean 4 only (no Mathlib). Check with
    lean proofs/Protocols.lean

  P1–P3: the lazy deadline that serves idle notifications, the idle policy
  (lock, screens off, suspend) and dwell click. Time is in natural-number
  ticks (the program uses `Instant`, monotonic nanoseconds, so there is no
  rounding and no wrap within a session).

  The lazy timer keeps one value per input event, `last` (the time of the
  newest activity), and one armed deadline. When the deadline fires at `t`:
    * if `last + θ ≤ t` it declares idle;
    * otherwise it re-arms at `last + θ`.
  The eager design (Smithay 0.7 `IdleNotifierState::notify_activity`)
  instead removes and re-inserts a timer for every notification object on
  every input event.
-/

namespace CaelumProtocols

/-! ## P1. Soundness and promptness -/

/-- What the timer does when it fires at `t` with newest activity `last`. -/
inductive Fire where
  | idle
  | rearm (deadline : Nat)
  deriving DecidableEq, Repr

def fire (θ last t : Nat) : Fire :=
  if last + θ ≤ t then .idle else .rearm (last + θ)

/-- Never early: idle is declared only after `θ` ticks without activity. -/
theorem lazy_idle_sound (θ last t : Nat) (h : fire θ last t = .idle) :
    last + θ ≤ t := by
  unfold fire at h
  by_cases hc : last + θ ≤ t
  · exact hc
  · simp [hc] at h

/-- A re-armed deadline is in the future, so firing makes progress. -/
theorem lazy_rearm_future (θ last t d : Nat) (h : fire θ last t = .rearm d) :
    t < d := by
  unfold fire at h
  by_cases hc : last + θ ≤ t
  · simp [hc] at h
  · simp [hc] at h; omega

/-- The armed deadline never lies after the true idle time: activity only
    moves `last` forward, so a deadline set from an older `last` is early,
    never late. -/
theorem lazy_deadline_not_late (θ lastArm lastNow : Nat) (h : lastArm ≤ lastNow) :
    lastArm + θ ≤ lastNow + θ := by omega

/-- Never late: with no activity after `last`, a timer armed at any
    `d ≤ last + θ` declares idle at `last + θ` exactly: if it fires early it
    re-arms there, and there it declares. -/
theorem lazy_idle_prompt (θ last d : Nat) (hd : d ≤ last + θ) :
    (fire θ last d = .idle ∧ d = last + θ) ∨
    (fire θ last d = .rearm (last + θ) ∧ fire θ last (last + θ) = .idle) := by
  unfold fire
  by_cases hc : last + θ ≤ d
  · left; simp [hc]; omega
  · right; simp [hc]

/-! ## P2. Wakeups while the user is active

While the user is active, every instant has an activity at most `δ` ticks
old (`δ` = the longest gap between input events, e.g. 1 ms for a 1000 Hz
mouse, or the dwell radius's crossing time). A re-arm at fire time `t` puts
the next deadline at `last + θ ≥ t − δ + θ`, so consecutive firings are at
least `θ − δ` apart. -/

theorem lazy_fire_gap (θ δ t last : Nat) (hrecent : t ≤ last + δ) (hlt : δ < θ) :
    t + (θ - δ) ≤ last + θ := by omega

/-- Any sequence of firings whose consecutive gaps are at least `g > 0`
    spreads out linearly. -/
theorem spread (f : Nat → Nat) (g : Nat) (hgap : ∀ k, f k + g ≤ f (k + 1)) :
    ∀ k, f 0 + k * g ≤ f k := by
  intro k
  induction k with
  | zero => simp
  | succ n ih =>
    have := hgap n
    rw [Nat.succ_mul]
    omega

/-- Wakeup bound: `n + 1` firings inside a window of length `T` with gaps of
    at least `g` need `n * g ≤ T`. With `g = θ − δ` (`lazy_fire_gap`): at
    most `T / (θ − δ) + 1` wakeups per span `T` of continuous activity, and
    no per-event timer work at all. -/
theorem lazy_wakeups_bound (f : Nat → Nat) (g s T n : Nat)
    (hgap : ∀ k, f k + g ≤ f (k + 1))
    (h0 : s ≤ f 0) (hn : f n ≤ s + T) :
    n * g ≤ T := by
  have := spread f g hgap n
  omega

/-- The eager design's cost over the same span: one timer re-registration
    per input event per notification object. -/
def eagerRearms (events objects : Nat) : Nat := events * objects

/-- The eager design re-arms at least once per event as soon as one
    notification object exists, so its work grows with the input rate while
    the lazy one's is independent of it. -/
theorem eager_grows_with_events (events objects : Nat) (h : 0 < objects) :
    events ≤ eagerRearms events objects := by
  unfold eagerRearms
  exact Nat.le_mul_of_pos_right events h

/-! ## P3. One timer for every threshold

Notification objects and the policy (lock, screens off, suspend) all
measure idle time from the same `last` (activity on the seat), so their
deadlines are `last + θᵢ`. The earliest of them is `last + min θᵢ`; arming
one timer there loses nothing: no pending threshold falls before it. -/

theorem min_threshold_first (last : Nat) (θs : List Nat) (m : Nat)
    (hm : ∀ θ ∈ θs, m ≤ θ) :
    ∀ θ ∈ θs, last + m ≤ last + θ := by
  intro θ hθ
  have := hm θ hθ
  omega

/-- Inhibition is read at fire time only. An inhibitor that is visible at
    the deadline counts as activity at that instant (re-arm `t + θ`); the
    result is the same as if it had reported activity continuously, because
    only the newest activity time matters to `fire`. -/
theorem newest_activity_suffices (θ a b t : Nat) (hab : a ≤ b) :
    fire θ (max a b) t = fire θ b t := by
  have : max a b = b := Nat.max_eq_right hab
  rw [this]

#print axioms lazy_idle_sound
#print axioms lazy_idle_prompt
#print axioms lazy_wakeups_bound
#print axioms newest_activity_suffices

end CaelumProtocols
