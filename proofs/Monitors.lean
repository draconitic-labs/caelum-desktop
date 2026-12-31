/-
  Caelum shell: the system monitor, thermal monitor and CatWalk widgets. Core Lean 4 only.

  Check: lean proofs/Monitors.lean

  Times are whole milliseconds of the wall clock. The sensor hub ticks the
  monitors and the cat every `S` = 500 ms on the wall-clock grid
  (`aligned_ticks_share_base`, `chain_union_is_one_progression`); the
  cat's speed is re-read once per CPU second `P` = 1000 ms.
-/

namespace CaelumMonitors

/-! ## 1. How many frames Plasma's cat shows per CPU second

CatWalk Enhanced runs a QML `Timer` with interval
`f = ceil(5000 / sqrt(cpu + 35) - 400)` ms. Every CPU update (rate-limited
to `P` = 1000 ms) changes `f`, and setting a running timer's interval
restarts it, so after an update at `T` the frames fall at `T + k·f` for
the `k ≥ 1` with `k·f < P`. That is exactly `k ≤ (P - 1) / f`, so the count
is `(P - 1) / f`: `catwalk.rs`, `frames_per_period`. -/

theorem frame_before_next_update_iff (k f P : Nat) (hf : 0 < f) (hP : 0 < P) :
    k * f < P ↔ k ≤ (P - 1) / f := by
  rw [Nat.le_div_iff_mul_le hf]
  omega

/-- The frames before the next update are exactly `1 ..= (P - 1) / f`:
counting them over `List.range P` (every candidate `k < P`, since
`k·f < P` forces `k < P`) gives `(P - 1) / f`. -/
theorem countP_range_le (m n : Nat) :
    (List.range n).countP (fun k => 0 < k ∧ k ≤ m) = min (n - 1) m := by
  induction n with
  | zero => simp
  | succ n ih =>
    rw [List.range_succ, List.countP_append, ih]
    by_cases h : 0 < n ∧ n ≤ m
    · simp [h]
      omega
    · simp only [List.countP_cons, List.countP_nil]
      split
      · rename_i hc
        exact absurd (by simpa using hc) h
      · omega

theorem countP_initial_segment (m n : Nat) (h : m < n) :
    (List.range n).countP (fun k => 0 < k ∧ k ≤ m) = m := by
  rw [countP_range_le]
  omega

theorem frames_per_period (f P : Nat) (hf : 0 < f) (hP : 0 < P) :
    (List.range P).countP (fun k => 0 < k ∧ k * f < P) = (P - 1) / f := by
  have hm : (P - 1) / f < P := by
    have := Nat.div_le_self (P - 1) f
    omega
  rw [← countP_initial_segment ((P - 1) / f) P hm]
  apply List.countP_congr
  intro k _
  simp only [decide_eq_true_eq]
  rw [frame_before_next_update_iff k f P hf hP]

/-! ## 2. The range of `n` on this machine

The interval ranges over `31 ..= 446` ms as `cpu` goes from 100 to 0
(checked numerically in `catwalk.rs` tests; real square roots are not in
core Lean). Over that range the cat shows between 2 and 32 frames per
second. -/

theorem frames_range (f : Nat) (h1 : 31 ≤ f) (h2 : f ≤ 446) :
    2 ≤ 999 / f ∧ 999 / f ≤ 32 := by
  constructor
  · have : 999 / 446 ≤ 999 / f := Nat.div_le_div_left h2 (by omega)
    have h446 : 999 / 446 = 2 := by decide
    omega
  · have : 999 / f ≤ 999 / 31 := Nat.div_le_div_left h1 (by omega)
    have h31 : 999 / 31 = 32 := by decide
    omega

/-! ## 3. Where Caelum puts those frames

Caelum keeps Plasma's count `n` per CPU second but spaces the frames
evenly: frame `j` at `T + j·P/n` (integer division), `j = 1 ..= n`. The last
frame is the next CPU tick itself, and for even `n` the middle frame is
the half-second tick, so those frames cost no wakeup of their own. -/

theorem last_frame_on_tick (n P : Nat) (hn : 0 < n) : n * P / n = P := by
  rw [Nat.mul_comm]
  exact Nat.mul_div_cancel P hn

theorem middle_frame_on_half_tick (m P : Nat) (hm : 0 < m) :
    m * P / (2 * m) = P / 2 := by
  rw [Nat.mul_comm 2 m, ← Nat.div_div_eq_div_mul, Nat.mul_comm m P,
    Nat.mul_div_cancel P hm]

/-- No other frame lands on the 500 ms grid, for every `n` the cat can
show (`frames_range`): frame `j < n` is on the grid exactly when
`2·j = n`. The rounding `j·1000/n` could in principle land on 500 for
large `n` (`n = 999`, `j = 500`), which is why this is checked over the
actual domain rather than claimed for all `n`. -/
theorem only_the_middle_frame_on_the_grid :
    (List.range 33).all (fun n =>
      n < 2 || (List.range n).all (fun j =>
        j == 0 || (decide ((j * 1000 / n) % 500 = 0) == decide (2 * j = n)))) = true := by
  decide

/-- Boundary: the claim fails for unrestricted `n`, because of rounding. -/
theorem rounding_can_hit_the_grid : (500 * 1000 / 999) % 500 = 0 ∧ 2 * 500 ≠ 999 := by
  decide

/-! ## 4. Wakeups per second

Per CPU second the hub wakes at `T + 500` and `T + 1000` (2 instants). The
`n` frames add the instants that are not already ticks: by §3, frame `n`
is a tick and frame `n/2` is a tick when `n` is even, and no other frame
is. So the panel wakes `2 + (n - 1) - [2 ∣ n] = n + 1 - [2 ∣ n]` times per
second: 2 at idle (`n = 2`), against `2 + n` when the cat keeps its own
phase as in Plasma. Any schedule showing `n` distinct frame instants in
the second wakes at least `n` times, so even `n` is optimal; odd `n`
costs one wakeup above that bound, the price of an even gait. -/

def wakeups (n : Nat) : Nat := n + 1 - (if n % 2 = 0 then 1 else 0)

theorem idle_two_wakeups : wakeups 2 = 2 := by decide

theorem wakeups_at_least_frames (n : Nat) : n ≤ wakeups n := by
  unfold wakeups
  split <;> omega

theorem wakeups_even_optimal (n : Nat) (h : n % 2 = 0) : wakeups n = n := by
  unfold wakeups
  simp [h]

theorem caelum_saves_over_own_phase (n : Nat) (hn : 2 ≤ n) : wakeups n + 1 ≤ 2 + n := by
  unfold wakeups
  split <;> omega

/-! ## 5. Line chart history

Plasma's line face keeps `historyAmount` = 60 s of points, one per backend
update (`BackendUpdateInterval`, 500 ms, measured on the user's bus): 120
points. The ring in `system_monitor.rs` holds exactly that many. -/

theorem line_history_points : 60 * 1000 / 500 = 120 := by decide

end CaelumMonitors
