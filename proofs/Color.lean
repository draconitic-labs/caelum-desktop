/-!
# Gap "no colour management": checked claims

Core Lean 4 only (no Mathlib). Real-number transfer functions are not
modelled; where a claim is about x^(1/2.2) the file checks its integer
core (p^(10/22) > q ⟺ p^10 > q^22 for positive reals, stated on paper).

* C1a `rowsum_diag`, `neutral_fixed`: greys are fixed points.
* C1b `srgb_blue_outside_panel`: the panel cannot show sRGB blue, so the
  shader must clamp.
* C1d `area_ratio`: the panel's gamut is 110–111% of sRGB's.
* C2  `lut_true_above`, `lut_interp_below`: a 1024-entry GAMMA_LUT is
  more than 2 code values too dark near black (candidate B loses).
* C3  `stages_compose`: the gamma table follows the colour transform.
* C4  `kwin_shift_bound`, `kwin_crushes_translucent`: KWin's offset on
  premultiplied colour sends a translucent dark grey to black.
* C5  `identity_when_equal`: equal descriptions give the identity.
* C6  `ids_fresh`, `ids_nonzero`, `create_ok_iff`, `set_twice_fails`:
  protocol bookkeeping.
-/

namespace Color

/-! ## C1a: the neutral axis -/

/-- A 3×3 matrix over ℤ (the ring witness; the proof uses only ring laws). -/
structure M3 where
  a : Int
  b : Int
  c : Int
  d : Int
  e : Int
  f : Int
  g : Int
  h : Int
  i : Int

/-- `m · (x, y, z)`. -/
def M3.apply (m : M3) (x y z : Int) : Int × Int × Int :=
  (m.a * x + m.b * y + m.c * z, m.d * x + m.e * y + m.f * z, m.g * x + m.h * y + m.i * z)

private theorem row (p q r t : Int) (h : p + q + r = 1) : p * t + q * t + r * t = t := by
  rw [← Int.add_mul, ← Int.add_mul, h, Int.one_mul]

/-- A matrix whose rows sum to 1 (relative colorimetric with exact white
adaptation: N_D⁻¹·Bradford·N_S·1 = 1) maps (t, t, t) to itself. -/
theorem rowsum_diag (m : M3) (h1 : m.a + m.b + m.c = 1) (h2 : m.d + m.e + m.f = 1)
    (h3 : m.g + m.h + m.i = 1) (t : Int) : m.apply t t t = (t, t, t) := by
  simp only [M3.apply, row _ _ _ t h1, row _ _ _ t h2, row _ _ _ t h3]

/-- The per-pixel map `enc ∘ lin ∘ dec` (channel-wise transfer functions
around a linear map) fixes every grey when `lin` fixes the diagonal and
`enc` undoes `dec`. -/
theorem neutral_fixed {α β : Type} (dec : α → β) (enc : β → α)
    (lin : β × β × β → β × β × β) (hinv : ∀ x, enc (dec x) = x)
    (hdiag : ∀ y, lin (y, y, y) = (y, y, y)) (g : α) :
    (enc (lin (dec g, dec g, dec g)).1, enc (lin (dec g, dec g, dec g)).2.1,
      enc (lin (dec g, dec g, dec g)).2.2) = (g, g, g) := by
  simp [hdiag, hinv]

/-! ## C1b: sRGB blue is outside the panel's gamut

Coordinates scaled to a common integer grid: EDID values are k/1024,
sRGB values k/100; both are multiplied by 102400. -/

/-- Twice the signed area of (o, a, b): positive iff b is left of o→a. -/
def cross (o a b : Int × Int) : Int :=
  (a.1 - o.1) * (b.2 - o.2) - (a.2 - o.2) * (b.1 - o.1)

def edidR : Int × Int := (664 * 100, 348 * 100)
def edidG : Int × Int := (314 * 100, 652 * 100)
def edidB : Int × Int := (153 * 100, 51 * 100)
def srgbBlue : Int × Int := (15 * 1024, 6 * 1024)

/-- The panel's red primary is on one side of the green→blue edge and
sRGB blue (0.15, 0.06) on the other: outside the triangle. -/
theorem srgb_blue_outside_panel :
    0 < cross edidG edidB edidR ∧ cross edidG edidB srgbBlue < 0 := by
  decide

/-! ## C1d: the gamut area ratio -/

/-- Twice the signed area of a triangle. -/
def area2 (p q r : Int × Int) : Int :=
  p.1 * (q.2 - r.2) + q.1 * (r.2 - p.2) + r.1 * (p.2 - q.2)

/-- sRGB in units of 1/10000, the EDID in units of 1/1024. -/
def srgbArea2 : Int := area2 (6400, 3300) (3000, 6000) (1500, 600)
def edidArea2 : Int := area2 (664, 348) (314, 652) (153, 51)

/-- 1.10 < (edid / 1024²) / (srgb / 10⁸) < 1.11. -/
theorem area_ratio :
    110 * srgbArea2 * 1024 ^ 2 < 100 * edidArea2 * 10 ^ 8 ∧
      100 * edidArea2 * 10 ^ 8 < 111 * srgbArea2 * 1024 ^ 2 := by
  decide

/-! ## C2: a uniform GAMMA_LUT near black

The LUT holds x^(1/2.2) at x = i/1023; at x = 1/2046 the hardware
interpolates half way between entry 0 (= 0) and entry 1. -/

/-- The true value (1/2046)^(1/2.2) exceeds 7.6/255:
(76/2550)^22 < (1/2046)^10. -/
theorem lut_true_above : 76 ^ 22 * 2046 ^ 10 < 2550 ^ 22 := by decide

/-- The interpolated value ½·(1/1023)^(1/2.2) is below 5.5/255:
(1/1023)^10 < (11/255)^22. -/
theorem lut_interp_below : 255 ^ 22 < 11 ^ 22 * 1023 ^ 10 := by decide

/-- So the error is above 2.1 code values (of 255) there. -/
theorem lut_error_exceeds_two : (76 : Int) - 55 > 20 := by decide

/-! ## C3: the gamma table after the colour transform -/

/-- What the display receives: the gamma client's table applied to the
shader's output. -/
def display {α : Type} (table : α → α) (T : α → α) (c : α) : α := table (T c)

theorem stages_compose {α : Type} (T : α → α) : display id T = T := rfl

/-! ## C4: KWin's black-point offset on premultiplied colour

For an sRGB source (0.2–80 cd/m²) on DP-3 (0.01–200), a pixel of
un-premultiplied value c and alpha a comes out as
M·c^2.2 − s·(1 − a)/a with s = 0.2/79.8 − 0.01/199.99. -/

/-- s > 0.00245: 2/798 − 1/19999 > 245/100000. -/
theorem kwin_shift_bound : 245 * 798 * 19999 < (2 * 19999 - 798) * 100000 := by decide

/-- For c = 0.05 (12.75/255) and a = ½ the shift exceeds c^2.2, so the
result is negative and clamps to black: (51/1020)^22 < (245/100000)^10. -/
theorem kwin_crushes_translucent : 51 ^ 22 * 100000 ^ 10 < 245 ^ 10 * 1020 ^ 22 := by decide

/-! ## C5: identity when the descriptions agree -/

/-- With the luminance maps inverse to each other, the matrix the
identity and `enc` undoing `dec`, the conversion is the identity. -/
theorem identity_when_equal {α β : Type} (dec : α → β) (enc : β → α)
    (before after : β → β) (hinv : ∀ x, enc (dec x) = x) (hlum : ∀ y, after (before y) = y)
    (c : α) : enc (after (id (before (dec c)))) = c := by
  simp [hlum, hinv]

/-! ## C6: protocol bookkeeping -/

/-- The i-th id issued after a counter at n. -/
def idAt (n i : Nat) : Nat := n + 1 + i

/-- Ids are never recycled: distinct issues give distinct ids. -/
theorem ids_fresh (n i j : Nat) (h : i ≠ j) : idAt n i ≠ idAt n j := by
  unfold idAt; omega

/-- Zero is reserved and never sent. -/
theorem ids_nonzero (n i : Nat) : idAt n i ≠ 0 := by
  unfold idAt; omega

/-- The parametric creator's required properties. -/
structure Creator where
  tf : Option Nat := none
  prim : Option Nat := none

inductive Req where
  | setTf (v : Nat)
  | setPrim (v : Nat)

/-- One set request: `none` is the protocol error `already_set`. -/
def step (c : Creator) : Req → Option Creator
  | .setTf v => if c.tf.isSome then none else some { c with tf := some v }
  | .setPrim v => if c.prim.isSome then none else some { c with prim := some v }

/-- `create` succeeds (no `incomplete_set`) iff both are set. -/
def createOk (c : Creator) : Bool := c.tf.isSome && c.prim.isSome

theorem create_ok_iff (c : Creator) :
    createOk c = true ↔ c.tf.isSome = true ∧ c.prim.isSome = true := by
  simp [createOk]

theorem set_twice_fails (c : Creator) (v w : Nat) :
    (step c (.setTf v)).bind (fun c' => step c' (.setTf w)) = none ∧
      (step c (.setPrim v)).bind (fun c' => step c' (.setPrim w)) = none := by
  constructor <;> cases c with
  | mk tf prim => cases tf <;> cases prim <;> simp [step]

end Color

#print axioms Color.rowsum_diag
#print axioms Color.neutral_fixed
#print axioms Color.srgb_blue_outside_panel
#print axioms Color.area_ratio
#print axioms Color.lut_true_above
#print axioms Color.lut_interp_below
#print axioms Color.kwin_crushes_translucent
#print axioms Color.identity_when_equal
#print axioms Color.ids_fresh
#print axioms Color.set_twice_fails
