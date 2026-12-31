/-
  Caelum gap 17: protocols KWin offers that Caelum lacks.

  Core Lean 4 only: `lean proofs/KwinProtocols.lean`.

  * `Shadow` — KWin's `distributeHorizontally` (scene/shadowitem.cpp), in
               doubled integer coordinates: the two tiles meet exactly at
               the midpoint of their overlap (S1), keep non-negative width
               (S2), and are untouched when they do not overlap (S3).
               On plain integers KWin's formula overlaps by one
               (`odd_boundary`); Caelum's program cuts both at one point
               (`meet_int`, `widths_int`), within half a pixel of KWin's
               seam (`seam_error`).
  * `Blur`   — the blurred background depends only on the elements below
               the window: equal below-lists give equal backgrounds (B1),
               elements above never matter (B2), and a changed element
               below does (B3, counterexample). B4: the pass-count sum.
-/

namespace Caelum.KwinProtocols

/-! ## Shadow: the corner and edge tiles never overlap

An interval is `(l, r)`. KWin, for a left tile `a` and a right tile `b`:

```
if a.r > b.l:
  boundedRight = min(a.r, b.r); boundedLeft = max(a.l, b.l)
  half = (boundedRight - boundedLeft) / 2
  a.r = boundedRight - half; b.l = boundedLeft + half
```

Coordinates are reals in KWin; here they are integers doubled, so `half`
is exact: `x2 = 2·x`. -/

namespace Shadow

structure Iv where
  l : Int
  r : Int
deriving DecidableEq, Repr

/-- `distributeHorizontally` on doubled coordinates (every input even). -/
def distribute (a b : Iv) : Iv × Iv :=
  if a.r > b.l then
    let br := min a.r b.r
    let bl := max a.l b.l
    let half := (br - bl) / 2
    ({ a with r := br - half }, { b with l := bl + half })
  else (a, b)

/-- Doubled coordinates: all four ends even, so `br - bl` is even and the
division by two is exact. -/
def even2 (x : Int) : Prop := x % 2 = 0

/-- S1: after distribution of overlapping tiles the left tile ends exactly
where the right one starts: no overlap (the shadow is translucent, an
overlap would double its alpha) and no gap. -/
theorem meet (a b : Iv) (h : a.r > b.l)
    (ea : even2 a.l) (eb : even2 a.r) (ec : even2 b.l) (ed : even2 b.r) :
    (distribute a b).1.r = (distribute a b).2.l := by
  unfold distribute even2 at *
  simp only [h, ite_true]
  simp only [Int.min_def, Int.max_def]
  split <;> (try split) <;> omega

/-- S2: tiles laid out left-to-right (each starts no later than the other
and ends no later than the other) keep non-negative widths. -/
theorem widths (a b : Iv) (h : a.r > b.l)
    (hl : a.l ≤ b.l) (hr : a.r ≤ b.r)
    (ea : even2 a.l) (eb : even2 a.r) (ec : even2 b.l) (ed : even2 b.r) :
    (distribute a b).1.l ≤ (distribute a b).1.r
      ∧ (distribute a b).2.l ≤ (distribute a b).2.r := by
  unfold distribute even2 at *
  simp only [h, ite_true]
  simp only [Int.min_def, Int.max_def]
  split <;> (try split) <;> omega

/-- S3: tiles that do not overlap are left as they are. -/
theorem untouched (a b : Iv) (h : ¬ a.r > b.l) : distribute a b = (a, b) := by
  unfold distribute
  simp [h]

/-- The boundary of S1: KWin's formula on plain integers (an odd overlap)
halves with a lost unit, and the tiles overlap by one pixel. -/
theorem odd_boundary :
    let p := distribute ⟨0, 3⟩ ⟨0, 3⟩
    p.1.r ≠ p.2.l := by
  decide

/-- What Caelum runs (`protocols/shadow.rs`, `distribute`): integer
coordinates, both tiles cut at one point, the floored midpoint of the
overlap. -/
def distributeInt (a b : Iv) : Iv × Iv :=
  if a.r > b.l then
    let m := max a.l b.l + (min a.r b.r - max a.l b.l) / 2
    ({ a with r := m }, { b with l := m })
  else (a, b)

/-- S1 for the program: the tiles meet for every integer input. -/
theorem meet_int (a b : Iv) : a.r > b.l →
    (distributeInt a b).1.r = (distributeInt a b).2.l := by
  intro h
  unfold distributeInt
  simp [h]

/-- S2 for the program: left-to-right tiles keep non-negative widths. -/
theorem widths_int (a b : Iv) (h : a.r > b.l)
    (hl : a.l ≤ b.l) (hr : a.r ≤ b.r) :
    (distributeInt a b).1.l ≤ (distributeInt a b).1.r
      ∧ (distributeInt a b).2.l ≤ (distributeInt a b).2.r := by
  unfold distributeInt
  simp only [h, ite_true]
  simp only [Int.min_def, Int.max_def]
  split <;> (try split) <;> omega

/-- The rounding: in doubled coordinates the program's seam `2m` lies
within one unit (half a pixel) below KWin's exact midpoint `lo + hi`. -/
theorem seam_error (lo hi : Int) :
    let m := lo + (hi - lo) / 2
    lo + hi - 1 ≤ 2 * m ∧ 2 * m ≤ lo + hi := by
  simp only
  omega

end Shadow

/-! ## Blur: what the blurred background depends on

A frame composes its elements top first over a base (`foldr`: the head is
drawn last). The window with the blur region sits at some place in the
list; `above` are the elements before it, `below` those after it. The
blur reads the background: the composition of `below` alone. -/

namespace Blur

variable {P C E : Type}

def compose (draw : E → (P → C) → (P → C)) (base : P → C) (es : List E) : P → C :=
  es.foldr draw base

/-- The background the blur reads: everything below the window. -/
def background (draw : E → (P → C) → (P → C)) (base : P → C)
    (_above : List E) (below : List E) : P → C :=
  compose draw base below

/-- B1: equal elements below give an equal background, so a cached blur
of it is exact. (Equality of elements is what the cache signature —
id, commit, geometry, alpha — stands for.) -/
theorem cache_valid (draw : E → (P → C) → (P → C)) (base : P → C)
    (above above' below below' : List E) (h : below = below') :
    background draw base above below = background draw base above' below' := by
  subst h; rfl

/-- B2: whatever is above the window never changes the background. -/
theorem above_irrelevant (draw : E → (P → C) → (P → C)) (base : P → C)
    (above above' below : List E) :
    background draw base above below = background draw base above' below := rfl

/-- One pixel, `Nat` colours, an element paints its colour. -/
def paint : Nat → (Unit → Nat) → (Unit → Nat) := fun e _ _ => e

/-- B3: an element below that changes (colour 3 becomes 4) changes the
background, so the cache must be redone. -/
theorem must_redo :
    background paint (fun _ => 0) [] [3] () ≠ background paint (fun _ => 0) [] [4] () := by
  decide

/-! ### B4: the passes' cost

Level `k` of the dual Kawase pyramid has `|B| / 4^k` pixels. Over `n`
levels, scaled by `4^n` to stay in `Nat`: `Σ_{k=1}^{n} 4^(n-k)` texels per
`4^n` pixels of `B`, and `3 · Σ = 4^n − 1`. -/

def levels : Nat → Nat
  | 0 => 0
  | n + 1 => 4 * levels n + 1

/-- `levels n = Σ_{k=1}^{n} 4^(n-k)`, by its recurrence. -/
theorem levels_closed (n : Nat) : 3 * levels n + 1 = 4 ^ n := by
  induction n with
  | zero => rfl
  | succ n ih =>
    simp only [levels, Nat.pow_succ]
    omega

/-- KWin's default: four iterations; the downsample passes write 255/256
of `|B|` in total (85 texels per 256 pixels of `B` at level 1 onwards,
`levels 4 = 85`), each reading 5 samples. -/
theorem default_levels : levels 4 = 85 ∧ 3 * 85 + 1 = 4 ^ 4 := by decide

/-- Per repaint of the window, KWin's passes cost `passes > 0` fetches;
the cache pays them only on frames whose below-signature changed. Over a
run of `f` frames with `c ≤ f` changes, the cached cost never exceeds
KWin's, and the saving is `(f - c) · passes`. -/
theorem cache_saving (f c passes final : Nat) (hc : c ≤ f) :
    c * passes + f * final ≤ f * passes + f * final
      ∧ (f * passes + f * final) - (c * passes + f * final) = (f - c) * passes := by
  constructor
  · exact Nat.add_le_add_right (Nat.mul_le_mul_right passes hc) _
  · rw [Nat.add_sub_add_right, ← Nat.sub_mul]

end Blur

end Caelum.KwinProtocols
