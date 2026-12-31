/-
  Caelum shell: the arithmetic behind the sensor/tick scheduler and popup placement. Core Lean 4 only (no Mathlib).

  Check: lean proofs/Shell.lean

  Times are whole milliseconds since the Unix epoch (wall clock), so a
  60 000 ms period lands on minute boundaries and every widget's ticks are
  aligned to one phase. A widget with period `p` is due at `t` iff `p ∣ t`.
-/

namespace CaelumShell

/-! ## 1. The next deadline of one period

`crates/caelum-shell/src/sensors/schedule.rs`, `next_due(p, t) = (t / p + 1) * p`:
the scheduler arms its one timer for the earliest of these over all
widgets. These three facts say that value is exactly the first tick of
period `p` strictly after `t`. -/

theorem next_due_is_tick (p t : Nat) : p ∣ (t / p + 1) * p :=
  Nat.dvd_mul_left p (t / p + 1)

theorem next_due_after (p t : Nat) (hp : 0 < p) : t < (t / p + 1) * p := by
  have h1 := Nat.div_add_mod t p
  have h2 := Nat.mod_lt t hp
  rw [Nat.succ_mul, Nat.mul_comm]
  omega

theorem next_due_least (p t m : Nat) (hp : 0 < p) (hm : p ∣ m) (ht : t < m) :
    (t / p + 1) * p ≤ m := by
  obtain ⟨k, rfl⟩ := hm
  have : t / p < k := (Nat.div_lt_iff_lt_mul hp).2 (by rw [Nat.mul_comm]; exact ht)
  rw [Nat.mul_comm p k]
  exact Nat.mul_le_mul_right p this

/-! ## 2. Which widgets are due when the timer fires

The timer can fire late (a busy loop) and the wall clock can step. The
hub therefore does not test `p ∣ now`; it asks whether a tick of period
`p` fell in `(last, now]`, the span since the previous tick it handled.
That test is one division per period: -/

theorem tick_in_span_iff (p a b : Nat) (hp : 0 < p) :
    (∃ m, p ∣ m ∧ a < m ∧ m ≤ b) ↔ a / p < b / p := by
  constructor
  · rintro ⟨m, ⟨k, rfl⟩, h1, h2⟩
    have hk : a / p < k := (Nat.div_lt_iff_lt_mul hp).2 (by rw [Nat.mul_comm]; exact h1)
    have hk2 : k ≤ b / p := (Nat.le_div_iff_mul_le hp).2 (by rw [Nat.mul_comm]; exact h2)
    omega
  · intro h
    refine ⟨(a / p + 1) * p, next_due_is_tick p a, next_due_after p a hp, ?_⟩
    have : a / p + 1 ≤ b / p := h
    calc (a / p + 1) * p ≤ (b / p) * p := Nat.mul_le_mul_right p this
      _ ≤ b := Nat.div_mul_le_self b p

/-- Boundary: testing only the instant the timer fired (`p ∣ b`) misses a
tick when the wakeup is late: period 1000, last 0, fired at 1003. -/
theorem exact_instant_test_misses : ¬ (1000 ∣ 1003) ∧ (0 / 1000 < 1003 / 1000) := by
  decide

/-! ## 3. How many wakeups

`aligned_ticks_share_base` (Caelum.lean) shows every due time is a multiple
of a common base. When the periods form a divisor chain with smallest
member `q` (every period a multiple of `q`, e.g. 100 ms, 1 s, 60 s), the
set of due times is exactly the multiples of `q`: the shell wakes `T / q`
times in a span `T`, the same as the fastest widget alone. The other
widgets' ticks cost no wakeup at all. -/

theorem chain_union_is_one_progression (p : Nat → Nat) (q : Nat) (i0 : Nat)
    (hq : p i0 = q) (hdiv : ∀ i, q ∣ p i) (t : Nat) :
    (∃ i, p i ∣ t) ↔ q ∣ t := by
  constructor
  · rintro ⟨i, hi⟩
    exact Nat.dvd_trans (hdiv i) hi
  · intro h
    exact ⟨i0, hq ▸ h⟩

/-- Boundary: without the chain the union is larger than either
progression. Periods 200 ms and 500 ms (scaled here by 1/100 to 2 and 5)
need wakeups at 2, 4, 5, 6, 8, 10 in the first span of 10: 6 rather than
the 5 of the faster period alone. -/
theorem no_chain_more_wakeups :
    ((List.range 11).filter (fun t => t > 0 ∧ (t % 2 = 0 ∨ t % 5 = 0))).length = 6 := by
  decide

/-! ## 4. Popup placement

A popup of width `w` over an anchor centred at `c` on an output of width
`W` is placed at `x = min (c - w/2) (W - w)` (natural subtraction clamps
at 0). It is on screen whenever it fits. -/

theorem popup_on_screen (c w W : Nat) (hfit : w ≤ W) :
    min (c - w / 2) (W - w) + w ≤ W := by
  omega

theorem popup_covers_anchor_when_room (c w W : Nat) (hfit : w ≤ W)
    (hroom : w / 2 ≤ c) (hright : c + (w - w / 2) ≤ W) :
    min (c - w / 2) (W - w) = c - w / 2 := by
  omega

end CaelumShell
