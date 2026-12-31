/-!
# Caelum window management

Lean 4.36.0, core only (no Mathlib). Check with
`lean proofs/Wm.lean` (exit 0, no `sorry`, no axioms
beyond Lean's own).

Each block names the program expression it justifies (file and function in
`crates/caelum-comp/src/wm/`) and the decision it supports.
-/

namespace CaelumWm

/-! ## W1. Tile edges from rounded prefix sums (`caelum-config/src/tiles.rs`, `split_edges`; was `wm/tile.rs` `column_edges`)

Decision: the custom tile layout's integer column edges are
`e k = round(x + W · (f₀ + … + f_{k-1}))` with `e 0 = x` and `e n = x + W`
forced, and column `k` is `[e k, e (k+1))`. The alternative, rounding each
column width independently and accumulating, can leave a gap or overrun the
work area (`rounded_widths_fail`). -/

/-- Sum of the widths `e (i+1) - e i` for `i < n`. -/
def widthSum (e : Nat → Int) : Nat → Int
  | 0 => 0
  | n + 1 => widthSum e n + (e (n + 1) - e n)

/-- The widths telescope to the distance between the end edges. -/
theorem widths_telescope (e : Nat → Int) (n : Nat) : widthSum e n = e n - e 0 := by
  induction n with
  | zero => simp [widthSum]
  | succ n ih => simp only [widthSum, ih]; omega

/-- With the end edges forced to the work area's sides, the columns cover
exactly the work area's width `W`: no gap, no overrun, for any rounding. -/
theorem columns_cover (e : Nat → Int) (n : Nat) (x W : Int)
    (h0 : e 0 = x) (hn : e n = x + W) : widthSum e n = W := by
  rw [widths_telescope]; omega

/-- Monotone edges give non-negative widths, so columns never overlap. -/
theorem column_width_nonneg (e : Nat → Int) (mono : ∀ i, e i ≤ e (i + 1)) (i : Nat) :
    0 ≤ e (i + 1) - e i := by
  have := mono i; omega

/-- Round-half-up division, the integer model of `round(a / b)`. -/
def roundDiv (a b : Nat) : Nat := (2 * a + b) / (2 * b)

/-- Rounding is monotone in the numerator, so edges computed from
non-decreasing prefix sums are monotone (premise of `column_width_nonneg`). -/
theorem roundDiv_mono (a a' b : Nat) (h : a ≤ a') : roundDiv a b ≤ roundDiv a' b := by
  unfold roundDiv
  exact Nat.div_le_div_right (by omega)

/-- Boundary: rounding three thirds of a 10 px area independently gives
3 + 3 + 3 = 9 px, leaving a 1 px gap. -/
theorem rounded_widths_fail : 3 * roundDiv 10 3 ≠ 10 := by decide

/-- The user's layout [0.25, 0.5, 0.25] on a 1920 px work area: edges
0, 480, 1440, 1920, all exact. -/
theorem owner_layout_edges :
    roundDiv (1920 * 1) 4 = 480 ∧ roundDiv (1920 * 3) 4 = 1440 ∧ roundDiv (1920 * 4) 4 = 1920 := by
  decide

/-! ## W2. Padding split (`wm/tile.rs`, `tile_window_rect`)

KWin applies half the padding on each side of an inner tile edge and the
full padding at the work area's edges (`Tile::windowGeometry`). In integer
pixels the two halves are `p / 2` and `p - p / 2`, so the gap between two
neighbouring tiles is exactly `p`. Halving both sides loses a pixel for odd
`p` (`halving_both_fails`). -/

theorem padding_split (p : Nat) : p / 2 + (p - p / 2) = p := by omega

theorem halving_both_fails : 5 / 2 + 5 / 2 ≠ 5 := by decide

/-! ## W3. Resize anchoring (`wm/resize.rs`, `on_commit`)

During an interactive resize from the left (top) edge the window's right
(bottom) edge stays put. The client chooses its final size (terminals round
to character cells), so the new location is computed at commit from the
committed size `c`: `x = x₀ + w₀ - c`. Computing it from the requested size
`r` moves the far edge by `r - c`. -/

theorem anchor_keeps_far_edge (x₀ w₀ c : Int) : (x₀ + w₀ - c) + c = x₀ + w₀ := by omega

theorem requested_size_drifts (x₀ w₀ r c : Int) :
    (x₀ + w₀ - r) + c = (x₀ + w₀) - (r - c) := by omega

/-! ## W4. One MRU list for Alt+Tab and focus fallback (`wm/focus.rs`)

Alt+Tab opens with the second entry selected and activating a window moves
it to the front. So two taps toggle between the two most recent windows and
leave the rest of the order as it was. Focus fallback on close or minimize
takes the front of the remaining list: the most recently used window.
Weakening found while proving: `rest` may even contain `a` or `b` again
(`List.erase` removes the first occurrence only); the list never does,
since each window appears once. -/

def toFront {α : Type} [DecidableEq α] (l : List α) (a : α) : List α := a :: l.erase a

theorem two_taps_toggle {α : Type} [DecidableEq α] (a b : α) (rest : List α)
    (hab : a ≠ b) :
    toFront (toFront (a :: b :: rest) b) a = a :: b :: rest ∧
    toFront (a :: b :: rest) b = b :: a :: rest := by
  have hba : b ≠ a := fun h => hab h.symm
  have e1 : (a :: b :: rest).erase b = a :: rest := by
    simp [hab]
  have e2 : (b :: a :: rest).erase a = b :: rest := by
    simp [hba]
  refine ⟨?_, ?_⟩
  · simp only [toFront, e1, e2]
  · simp only [toFront, e1]

/-! ## W5. The Market dock rectangle (`wm/rules.rs`, `dock_geometry`)

The script's `dockGeometry`: width `min(max(reserved, min_width), area.w)`,
flush with the area's right edge. With integer inputs `Math.round` is the
identity, so integer arithmetic reproduces it exactly; the rectangle lies
inside the area and touches its right edge. -/

theorem dock_inside (ax aw reserved minw : Int) (haw : 0 ≤ aw) (hm : 0 ≤ minw) :
    let w := min (max reserved minw) aw
    let x := ax + aw - w
    ax ≤ x ∧ x + w = ax + aw ∧ 0 ≤ w := by
  simp only
  refine ⟨?_, ?_, ?_⟩ <;> omega

end CaelumWm
