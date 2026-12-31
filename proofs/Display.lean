/-
  Display state for caelum-comp: the proofs behind the fix-display kinks
  (`crates/caelum-comp/src/backend/modeset.rs`, `color.rs` `cursor_copy`).

  Core Lean 4 only (checked with Lean 4.36.0):
      lean proofs/Display.lean
-/

namespace Display

/-! ## D1. Modeset state reaches a fixpoint

A property as `modeset::drift` sees it: whether it is mutable, the value
Caelum wants (`none`: left alone) and its current value. -/

structure Prop' where
  mutable : Bool
  target : Option Nat
  value : Nat

/-- Whether `drift` lists the property. -/
def drifts (p : Prop') : Bool :=
  p.mutable && match p.target with
    | some t => t != p.value
    | none => false

/-- The settings of `drift`: the drifting properties. -/
def drift (ps : List Prop') : List Prop' := ps.filter drifts

/-- A modeset that took the settings: each drifting property now holds
its target. -/
def applied (p : Prop') : Prop' :=
  if drifts p then
    match p.target with
    | some t => { p with value := t }
    | none => p
  else p

theorem applied_settles (p : Prop') : drifts (applied p) = false := by
  cases p with
  | mk m t v =>
    cases m <;> cases t <;> simp [applied, drifts]
    split <;> simp_all

/-- After a modeset that took them, the next rescan finds nothing to
set: no second modeset, whatever the state was. -/
theorem drift_after_apply (ps : List Prop') : drift (ps.map applied) = [] := by
  simp [drift, List.filter_eq_nil_iff, applied_settles]

/-- A display already in Caelum's state adds nothing to the modeset
(Smithay's commit is unchanged). -/
theorem clean_needs_nothing (ps : List Prop')
    (h : ∀ p ∈ ps, p.target = none ∨ p.target = some p.value ∨ p.mutable = false) :
    drift ps = [] := by
  simp only [drift, List.filter_eq_nil_iff]
  intro p hp
  rcases h p hp with h | h | h <;> simp [drifts, h]

/-- Only mutable properties with a target are ever written. -/
theorem drift_writes_only_wanted (ps : List Prop') :
    ∀ p ∈ drift ps, p.mutable = true ∧ p.target ≠ none := by
  intro p hp
  simp only [drift, List.mem_filter] at hp
  have h := hp.2
  cases p with
  | mk m t v => cases m <;> cases t <;> simp_all [drifts]

/-! ## D2. A refused setting forces at most one modeset

`modeset_state` forces a modeset when the drift is non-empty and differs
from the last one tried, or the link is bad. If the driver refuses the
settings, the properties keep their values, so later rescans see the same
drift. -/

/-- One rescan: whether it forces a modeset, and the new `tried`. -/
def step (tried d : List Nat) (bad : Bool) : Bool × List Nat :=
  (d ≠ [] && (d ≠ tried || bad), d)

/-- Forced modesets over `n` rescans that all see drift `d` with a good
link, starting from `tried`. -/
def forces : Nat → List Nat → List Nat → Nat
  | 0, _, _ => 0
  | n + 1, tried, d =>
    let (f, t) := step tried d false
    (if f then 1 else 0) + forces n t d

theorem ite_le_one {c : Prop} [Decidable c] : (if c then 1 else 0) ≤ 1 := by
  by_cases h : c <;> simp [h]

theorem forces_same (n : Nat) (d : List Nat) : forces n d d = 0 := by
  induction n with
  | zero => rfl
  | succ n ih => simp [forces, step, ih]

/-- However many hotplug events arrive, a refused drift costs one modeset
(none if it was already tried): no modeset loop. -/
theorem refused_forces_at_most_once (n : Nat) (tried d : List Nat) :
    forces n tried d ≤ 1 := by
  cases n with
  | zero => simp [forces]
  | succ n =>
    simp only [forces, step]
    rw [forces_same, Nat.add_zero]
    exact ite_le_one

/-! ## D3. The converted cursor is valid premultiplied colour

`convert_pixel` writes each channel as `round(clamp(c) · α · 255)` with
the pixel's alpha byte `a = α · 255`. With the clamped colour a fraction
`k / den`, `0 ≤ k ≤ den`, the rounded channel is
`(2 k a + den) / (2 den)`; it never exceeds `a`, so the cursor plane's
pre-multiplied blending never adds light the image does not have. -/

theorem channel_le_alpha (k den a : Nat) (hk : k ≤ den) (hd : 0 < den) :
    (2 * k * a + den) / (2 * den) ≤ a := by
  have h1 : k * a ≤ den * a := Nat.mul_le_mul_right a hk
  have h2 : 2 * k * a + den < (a + 1) * (2 * den) := by
    have : 2 * k * a = 2 * (k * a) := by rw [Nat.mul_assoc]
    rw [this, Nat.add_mul, Nat.one_mul, Nat.mul_comm a (2 * den), Nat.mul_assoc]
    omega
  have := (Nat.div_lt_iff_lt_mul (by omega)).2 h2
  omega

end Display
