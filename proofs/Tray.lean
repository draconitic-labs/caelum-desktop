/-
  Caelum tray and notifications: the arithmetic behind the notification
  popup's countdown ring (N3), popup stacking (N4)
  and notification ids (N1). Core Lean 4 only (no Mathlib).

  Check: lean proofs/Tray.lean
-/

namespace CaelumTray

/-! ## 1. The countdown ring redraws only when a pixel changes

A popup with timeout `T` ms draws its remaining time as an arc of
`px r = C * r / T` whole pixels of arc length, where `r` is the remaining
time and `C` the ring's circumference in pixels
(`notifications/popup.rs`, `arc_px`). Plasma animates the same ring with a
`NumberAnimation`, one frame per refresh: at 240 Hz that is 1200 redraws
for a 5 s popup. The pixels drawn change only when `px` changes. -/

/-- The arc length shown with `r` ms remaining. -/
def px (C T r : Nat) : Nat := C * r / T

/-- The exact next redraw: with `k ≥ 1` pixels showing, the arc drops below
`k` precisely once the remaining time is at most `(k * T - 1) / C`. The
code arms its one timer for that instant (no polling, no missed change). -/
theorem px_below_iff (C T r k : Nat) (hC : 0 < C) (hT : 0 < T) (hk : 0 < k) :
    px C T r < k ↔ r ≤ (k * T - 1) / C := by
  unfold px
  rw [Nat.div_lt_iff_lt_mul hT, Nat.le_div_iff_mul_le hC]
  have : 0 < k * T := Nat.mul_pos hk hT
  constructor
  · intro h; rw [Nat.mul_comm r C]; omega
  · intro h; rw [Nat.mul_comm C r]; omega

/-- The arc never grows as time passes. -/
theorem px_mono (C T r s : Nat) (h : s ≤ r) : px C T s ≤ px C T r :=
  Nat.div_le_div_right (Nat.mul_le_mul_left C h)

/-- At the start the ring is full. -/
theorem px_full (C T : Nat) (hT : 0 < T) : px C T T = C := by
  unfold px; exact Nat.mul_div_cancel C hT

/-- Strict drops of `f` along a list of samples. -/
def drops (f : Nat → Nat) : List Nat → Nat
  | a :: b :: rest => (if f b < f a then 1 else 0) + drops f (b :: rest)
  | _ => 0

/-- Along any non-increasing sequence of remaining times, the number of
redraws that change a pixel, plus the arc still showing, is at most the
arc at the start. So a whole popup costs at most `C` ring redraws,
however often the code might be woken; the timer of `px_below_iff` wakes
it exactly that often and no more. -/
theorem drops_bound (C T : Nat) :
    ∀ (a : Nat) (l : List Nat), List.Pairwise (· ≥ ·) (a :: l) →
      drops (px C T) (a :: l) + px C T ((a :: l).getLast (by simp)) ≤ px C T a
  | a, [], _ => by simp [drops]
  | a, b :: rest, h => by
    have hab : b ≤ a := (List.pairwise_cons.1 h).1 b (by simp)
    have ih := drops_bound C T b rest (List.pairwise_cons.1 h).2
    have hm := px_mono C T a b hab
    simp only [drops, List.getLast_cons_cons] at *
    split <;> omega

/-! ## 2. Popups stack without overlapping

Popups are anchored to the bottom-right corner of the work area. Popup
`i` (newest first) gets bottom margin `m i = edge + Σ_{j<i} (h j + gap)`
(`notifications/mod.rs`, `stack_margins`). It occupies
`[m i, m i + h i)` measured up from the bottom, and the next starts
`gap` above its top. -/

def margin (edge gap : Nat) (h : Nat → Nat) : Nat → Nat
  | 0 => edge
  | i + 1 => margin edge gap h i + h i + gap

theorem stacked_disjoint (edge gap : Nat) (h : Nat → Nat) (i : Nat) :
    margin edge gap h i + h i + gap = margin edge gap h (i + 1) := rfl

theorem stacked_increasing (edge gap : Nat) (h : Nat → Nat) (i j : Nat) (hij : i < j) :
    margin edge gap h i + h i ≤ margin edge gap h j := by
  induction j with
  | zero => omega
  | succ j ih =>
    simp only [margin]
    rcases Nat.lt_succ_iff_lt_or_eq.1 hij with h1 | h1
    · have := ih h1; omega
    · subst h1; omega

/-! ## 3. Notification ids

The specification reserves id 0 ("no notification to replace"). Ids
come from `next id = id % (2^32 - 1) + 1` (`notifications/server.rs`):
never 0, and every value in `1 .. 2^32 - 1` is used before one repeats. -/

def nextId (id : Nat) : Nat := id % 4294967295 + 1

theorem nextId_pos (id : Nat) : 0 < nextId id := by unfold nextId; omega

theorem nextId_le (id : Nat) : nextId id ≤ 4294967295 := by
  unfold nextId
  have := Nat.mod_lt id (show 0 < 4294967295 by decide)
  omega

theorem nextId_step (id : Nat) (h : id < 4294967295) : nextId id = id + 1 := by
  unfold nextId; rw [Nat.mod_eq_of_lt h]

end CaelumTray
