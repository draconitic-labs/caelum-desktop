/-!
# The 21 unmapped Plasma shortcuts

Lean 4.36.0, core only (no Mathlib). Check with
`lean proofs/Shortcuts.lean` (exit 0, no `sorry`,
no axioms beyond Lean's own).

Each block names the program expression it justifies and the decision it
supports. Proofs are about integers; the f64 program keeps the integer
argument valid because every integer boundary is computed once and shared
(G1), so float drift in the fractions cannot open a gap.
-/

namespace Shortcuts

/-! ## G1. A tile tree partitions its rectangle exactly
(`caelum-comp/src/wm/tile_tree.rs`, `leaf_rects`)

Decision: the custom tile layout becomes a tree (KWin's `CustomTile`:
horizontal and vertical splits, any depth). Each split position is rounded
to an integer **once** and clamped into its parent; both children use that
same integer as their shared edge. KWin instead rounds every tile's x, y,
width and height independently (`Tile::absoluteGeometry`), which can leave
an uncovered pixel column (`independent_rounding_gap`).

Model: a binary tree of cuts. An n-ary KWin split of k children is k-1
nested binary cuts with the same boundaries, so the model covers it. A
point is a pixel `(x, y)`; a rectangle is half-open `[x0, x1) × [y0, y1)`. -/

structure Rect where
  x0 : Int
  y0 : Int
  x1 : Int
  y1 : Int

def Rect.mem (r : Rect) (x y : Int) : Prop :=
  r.x0 ≤ x ∧ x < r.x1 ∧ r.y0 ≤ y ∧ y < r.y1

/-- The cut, clamped into `[lo, hi]` (the program's `clamp`). -/
def clampTo (lo hi c : Int) : Int := max lo (min hi c)

inductive Tree where
  | leaf : Tree
  /-- A cut at column `c` (horizontal layout: left and right). -/
  | hcut : Int → Tree → Tree → Tree
  /-- A cut at row `c` (vertical layout: top and bottom). -/
  | vcut : Int → Tree → Tree → Tree

/-- How many leaves of `t`, laid out in `r`, contain the pixel `(x, y)`. -/
def count : Tree → Rect → Int → Int → Nat
  | .leaf, r, x, y => if r.x0 ≤ x ∧ x < r.x1 ∧ r.y0 ≤ y ∧ y < r.y1 then 1 else 0
  | .hcut c a b, r, x, y =>
      let m := clampTo r.x0 r.x1 c
      count a ⟨r.x0, r.y0, m, r.y1⟩ x y + count b ⟨m, r.y0, r.x1, r.y1⟩ x y
  | .vcut c a b, r, x, y =>
      let m := clampTo r.y0 r.y1 c
      count a ⟨r.x0, r.y0, r.x1, m⟩ x y + count b ⟨r.x0, m, r.x1, r.y1⟩ x y

/-- Outside its rectangle no leaf of a tree contains a pixel. -/
theorem count_outside (t : Tree) : ∀ (r : Rect) (x y : Int), ¬ r.mem x y → count t r x y = 0 := by
  induction t with
  | leaf =>
    intro r x y h
    simp only [Rect.mem] at h
    simp only [count]
    split
    · exact absurd ‹_› h
    · rfl
  | hcut c a b iha ihb =>
    intro r x y h
    simp only [Rect.mem] at h
    simp only [count]
    rw [iha ⟨r.x0, r.y0, clampTo r.x0 r.x1 c, r.y1⟩ x y (by simp only [Rect.mem, clampTo]; omega),
      ihb ⟨clampTo r.x0 r.x1 c, r.y0, r.x1, r.y1⟩ x y (by simp only [Rect.mem, clampTo]; omega)]
  | vcut c a b iha ihb =>
    intro r x y h
    simp only [Rect.mem] at h
    simp only [count]
    rw [iha ⟨r.x0, r.y0, r.x1, clampTo r.y0 r.y1 c⟩ x y (by simp only [Rect.mem, clampTo]; omega),
      ihb ⟨r.x0, clampTo r.y0 r.y1 c, r.x1, r.y1⟩ x y (by simp only [Rect.mem, clampTo]; omega)]

/-- **Exact cover.** Every pixel of the rectangle lies in exactly one leaf,
for any cut values (in or out of range) and any depth: no gap, no overlap. -/
theorem count_inside (t : Tree) : ∀ (r : Rect) (x y : Int), r.mem x y → count t r x y = 1 := by
  induction t with
  | leaf =>
    intro r x y h
    simp only [count]
    split
    · rfl
    · exact absurd h ‹_›
  | hcut c a b iha ihb =>
    intro r x y h
    simp only [count]
    simp only [Rect.mem] at h
    by_cases hx : x < clampTo r.x0 r.x1 c
    · have h1 := iha ⟨r.x0, r.y0, clampTo r.x0 r.x1 c, r.y1⟩ x y
        (by simp only [Rect.mem]; omega)
      have h2 := count_outside b ⟨clampTo r.x0 r.x1 c, r.y0, r.x1, r.y1⟩ x y
        (by simp only [Rect.mem]; omega)
      rw [h1, h2]
    · have h1 := count_outside a ⟨r.x0, r.y0, clampTo r.x0 r.x1 c, r.y1⟩ x y
        (by simp only [Rect.mem]; omega)
      have h2 := ihb ⟨clampTo r.x0 r.x1 c, r.y0, r.x1, r.y1⟩ x y
        (by simp only [Rect.mem, clampTo] at hx ⊢; omega)
      rw [h1, h2]
  | vcut c a b iha ihb =>
    intro r x y h
    simp only [count]
    simp only [Rect.mem] at h
    by_cases hy : y < clampTo r.y0 r.y1 c
    · have h1 := iha ⟨r.x0, r.y0, r.x1, clampTo r.y0 r.y1 c⟩ x y
        (by simp only [Rect.mem]; omega)
      have h2 := count_outside b ⟨r.x0, clampTo r.y0 r.y1 c, r.x1, r.y1⟩ x y
        (by simp only [Rect.mem]; omega)
      rw [h1, h2]
    · have h1 := count_outside a ⟨r.x0, r.y0, r.x1, clampTo r.y0 r.y1 c⟩ x y
        (by simp only [Rect.mem]; omega)
      have h2 := ihb ⟨r.x0, clampTo r.y0 r.y1 c, r.x1, r.y1⟩ x y
        (by simp only [Rect.mem, clampTo] at hy ⊢; omega)
      rw [h1, h2]

/-- The boundary: KWin's independent rounding of each tile's left edge and
width. Three thirds of a 10 px area: tiles at `round(10/3) = 3` and
`round(20/3) = 7`, each `round(10/3) = 3` wide, leave pixel 6 uncovered
(`[0,3) [3,6) [7,10)`). Rounding the shared boundaries once (G1) cannot. -/
def kwinLeft (num den W : Nat) : Nat := (2 * num * W + den) / (2 * den)

theorem independent_rounding_gap :
    kwinLeft 1 3 10 + kwinLeft 1 3 10 < kwinLeft 2 3 10 := by decide

/-! ## G2. Resizing a split keeps both sides at least the minimum
(`caelum-shell/src/shortcuts/tiles.rs`, `drag_boundary`)

Decision: dragging the boundary between neighbours `a` and `b` moves it by
`δ` clamped so that both stay at least `min` (KWin's minimum tile size,
0.15 of the area). The pair's total is preserved, so no other tile moves.
In integer units (the program uses fractions; G1 makes the pixels exact). -/

def dragA (a b m d : Int) : Int := max m (min (a + b - m) (a + d))

theorem drag_keeps_min (a b m d : Int) (h : 2 * m ≤ a + b) :
    m ≤ dragA a b m d ∧ m ≤ (a + b) - dragA a b m d := by
  simp only [dragA]; omega

theorem drag_keeps_total (a b m d : Int) :
    dragA a b m d + ((a + b) - dragA a b m d) = a + b := by omega

/-- Within the allowed range the boundary follows the pointer exactly. -/
theorem drag_follows (a b m d : Int) (h1 : m ≤ a + d) (h2 : a + d ≤ a + b - m) :
    dragA a b m d = a + d := by
  simp only [dragA]; omega

/-! ## G3. Walking activities with a frozen order
(`caelum-comp/src/wm/activities.rs`, `walk`)

Decision: as Plasma's `SortedActivitiesModel` (sorted by last use, updates
inhibited while the switcher is up), the order is frozen while the walk
shortcut's modifier is held, and each press moves one place with
wrap-around. The C++ `(n + (i + r) % n) % n` is Rust's `rem_euclid`. -/

/-- One step forward then one back returns to the start. -/
theorem walk_back (n i : Nat) (hi : i < n) : ((i + 1) % n + (n - 1)) % n = i := by
  have hn : 0 < n := by omega
  by_cases h : i + 1 < n
  · rw [Nat.mod_eq_of_lt h]
    have : i + 1 + (n - 1) = i + n := by omega
    rw [this, Nat.add_mod_right, Nat.mod_eq_of_lt hi]
  · have he : i + 1 = n := by omega
    rw [he, Nat.mod_self, Nat.zero_add, Nat.mod_eq_of_lt (by omega)]
    omega

/-- `k` presses from `c` land on `(c + k) % n`; for `0 < k < n` that is
never the start, so with two or more activities every press switches. -/
theorem walk_moves (n c k : Nat) (hc : c < n) (hk : 0 < k) (hkn : k < n) :
    (c + k) % n ≠ c := by
  intro h
  by_cases hs : c + k < n
  · rw [Nat.mod_eq_of_lt hs] at h; omega
  · have : (c + k) % n = c + k - n := by
      rw [Nat.mod_eq_sub_mod (by omega), Nat.mod_eq_of_lt (by omega)]
    omega

/-! ## G4. Keyboard backlight steps never stall
(`caelum-shell/src/shortcuts/power.rs`, `kbd_step`)

Decision: Caelum keeps powerdevil's step rule verbatim
(`BrightnessLogic::increased/decreased`, `KeyboardBrightnessLogic::
calculateSteps`), so the OSD shows the same percentages. Increase:
`step = s - (M - v - 1)·s / M`, value `round(step·M / s)`; decrease:
`step = (v - 1)·s / M`. The proofs show each key press always moves the
value (for every maximum `M` and step count `s`), so no extra "+1 when
nothing changed" rule is needed for keyboards (powerdevil's applies only
above 100 levels, to visible percent). Rounding half up is
`(2a + b) / (2b)`. -/

def roundDiv (a b : Nat) : Nat := (2 * a + b) / (2 * b)

theorem increase_moves (M s v : Nat) (hs : 0 < s) (hv : v < M) :
    v + 1 ≤ roundDiv ((s - (M - v - 1) * s / M) * M) s := by
  -- q·M ≤ (M - v - 1)·s, so (s - q)·M ≥ (v + 1)·s.
  have hq : (M - v - 1) * s / M * M ≤ (M - v - 1) * s := Nat.div_mul_le_self _ _
  have hqs : (M - v - 1) * s / M ≤ s := by
    apply Nat.div_le_of_le_mul
    have : (M - v - 1) * s ≤ M * s := Nat.mul_le_mul_right _ (by omega)
    exact this
  have key : (v + 1) * s ≤ (s - (M - v - 1) * s / M) * M := by
    rw [Nat.sub_mul]
    have e : (M - v - 1) * s + (v + 1) * s = M * s := by
      rw [← Nat.add_mul]; congr 1; omega
    have : s * M = M * s := Nat.mul_comm _ _
    omega
  simp only [roundDiv]
  apply (Nat.le_div_iff_mul_le (by omega)).mpr
  have : (v + 1) * (2 * s) = 2 * ((v + 1) * s) := by
    rw [Nat.mul_comm 2 s, ← Nat.mul_assoc, Nat.mul_comm (v + 1) s, Nat.mul_comm (s * (v + 1)) 2,
      Nat.mul_comm s (v + 1)]
  omega

theorem decrease_moves (M s v : Nat) (hs : 0 < s) (hv : 0 < v) :
    roundDiv ((v - 1) * s / M * M) s + 1 ≤ v := by
  have hq : (v - 1) * s / M * M ≤ (v - 1) * s := Nat.div_mul_le_self _ _
  have h1 : v * s = (v - 1) * s + s := by
    conv => lhs; rw [show v = (v - 1) + 1 by omega]
    rw [Nat.add_mul, Nat.one_mul]
  have h2 : v * (2 * s) = 2 * (v * s) := Nat.mul_left_comm _ _ _
  have hlt : (2 * ((v - 1) * s / M * M) + s) / (2 * s) < v := by
    apply (Nat.div_lt_iff_lt_mul (by omega)).mpr
    omega
  simp only [roundDiv]
  omega

/-! ## G5. Power profile cycling visits every profile
(`caelum-shell/src/shortcuts/power.rs`, `next_profile`)

Decision: powerdevil's `(index + 1) % count` over the daemon's `Profiles`
order. `n` presses from any profile come back to it, and before that each
profile is visited once (G3's `walk_moves` with `k < n`). -/

theorem cycle_returns (n i : Nat) (hi : i < n) : (i + n) % n = i := by
  rw [Nat.add_mod_right, Nat.mod_eq_of_lt hi]

end Shortcuts
