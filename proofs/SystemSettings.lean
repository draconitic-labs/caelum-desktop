/-
  System Settings changes under Caelum.

  A config is a function from leaf paths to values (TOML tables flattened to
  their leaves; arrays are single leaves). Three configs meet when a Plasma
  file changes:

    u     caelum.toml as it is now (it may hold hand edits),
    a     the import of Plasma's files before the change (the snapshot),
    b     the import after the change.

  `merge` writes into `u` exactly the leaves where `a` and `b` differ, and
  nowhere else; leaves in `excluded` (shortcuts, panels, outputs: owned by
  other code) are never written. No table from Plasma files to Caelum
  sections is needed: the importer is the only mapping.

  Lean 4 core only. Checked with `lean SystemSettings.lean`.
-/

namespace SystemSettings

variable {K V : Type} [DecidableEq V]

/-- The leaves of `b` that differ from `a`, written over `u`
    (`plasma_merge` in `caelum-kwin/src/sync.rs`). -/
def merge (excluded : K → Bool) (u a b : K → V) : K → V :=
  fun k => if excluded k = false ∧ a k ≠ b k then b k else u k

/-- A leaf the change did not touch keeps caelum.toml's value: hand edits
    survive every unrelated change. -/
theorem keeps_untouched (ex : K → Bool) (u a b : K → V) (k : K) (h : a k = b k) :
    merge ex u a b k = u k := by
  simp [merge, h]

/-- A leaf the change touched (outside the excluded subtrees) takes Plasma's
    new value: the KCM's change is what Caelum gets. -/
theorem takes_changed (ex : K → Bool) (u a b : K → V) (k : K)
    (he : ex k = false) (h : a k ≠ b k) : merge ex u a b k = b k := by
  simp [merge, he, h]

/-- Excluded leaves are never written. -/
theorem excluded_untouched (ex : K → Bool) (u a b : K → V) (k : K) (he : ex k = true) :
    merge ex u a b k = u k := by
  simp [merge, he]

/-- A file event that changed no imported value (a KCM rewriting the same
    values, a group Caelum does not import) changes nothing: no write and
    no reload are needed. -/
theorem noop (ex : K → Bool) (u a : K → V) : merge ex u a a = u := by
  funext k
  simp [merge]

/-- Applying the same change twice is applying it once (a duplicate event,
    or a restart that finds the snapshot already at `b`, rewrites nothing). -/
theorem idempotent (ex : K → Bool) (u a b : K → V) :
    merge ex (merge ex u a b) a b = merge ex u a b := by
  funext k
  unfold merge
  by_cases h : ex k = false ∧ a k ≠ b k <;> simp [h]

/-- After a merge, caelum.toml agrees with the new import on every leaf where
    it agreed with the old one or that changed: the merge never makes
    Caelum differ from Plasma where it did not before. -/
theorem agreement_grows (ex : K → Bool) (u a b : K → V) (k : K)
    (he : ex k = false) (h : u k = a k) : merge ex u a b k = b k := by
  unfold merge
  by_cases hab : a k = b k
  · simp [hab]; rw [h, hab]
  · simp [he, hab]

/-- Coalescing two changes (events merged by the debounce, or made while
    Caelum was not running and found at start from the saved snapshot)
    gives the same leaf as applying them one by one, except where the leaf
    was changed and changed back. There the stepwise result is Plasma's
    value and the coalesced one keeps caelum.toml's: the one place where
    the debounce or a missed event is observable. -/
theorem coalesce (ex : K → Bool) (u a b c : K → V) (k : K) :
    merge ex (merge ex u a b) b c k = merge ex u a c k ∨ (a k = c k ∧ a k ≠ b k) := by
  unfold merge
  by_cases he : ex k = false
  · by_cases hab : a k = b k
    · by_cases hbc : b k = c k
      · left; simp [he, hab, hbc]
      · left; simp [he, hab, hbc]
    · by_cases hbc : b k = c k
      · by_cases hac : a k = c k
        · right; exact ⟨hac, hab⟩
        · left; simp [he, hbc, hac]
      · by_cases hac : a k = c k
        · right; exact ⟨hac, hab⟩
        · left; simp [he, hbc, hac]
  · left
    have : ex k = true := by cases h : ex k <;> simp_all
    simp [this]

/-- The smallest case where coalescing is visible: one leaf, set by hand
    to 2, Plasma 0 → 1 → 0. Step by step it ends at 0, coalesced at 2. -/
example :
    let ex : Unit → Bool := fun _ => false
    let u : Unit → Nat := fun _ => 2
    let a : Unit → Nat := fun _ => 0
    let b : Unit → Nat := fun _ => 1
    (merge ex (merge ex u a b) b a () = 0) ∧ (merge ex u a a () = 2) := by
  decide

/-! Virtual desktops served as KWin's `org.kde.KWin.VirtualDesktopManager`.
    KWin's ids are opaque strings; Caelum's desktops are a list of names.
    The daemon keeps a list of ids beside the names and edits both with the
    same operation, so an id names the same desktop across creations and
    removals (the KCM's sync loop matches desktops by id). -/

/-- `createDesktop(position, name)`: KWin clamps the position to the count. -/
def insertAt {α : Type} (xs : List α) (p : Nat) (x : α) : List α :=
  xs.take p ++ x :: xs.drop p

theorem insertAt_length {α : Type} (xs : List α) (p : Nat) (x : α) :
    (insertAt xs p x).length = xs.length + 1 := by
  unfold insertAt
  simp only [List.length_append, List.length_take, List.length_cons, List.length_drop]
  omega

/-- Ids and names stay paired: inserting into both at the same position
    keeps them the same length, so `zip` loses no desktop. -/
theorem paired_insert {α β : Type} (ids : List α) (names : List β) (p : Nat) (i : α) (n : β)
    (h : ids.length = names.length) :
    (insertAt ids p i).length = (insertAt names p n).length := by
  simp [insertAt_length, h]

/-- Removing the desktop at index `j` from both lists keeps them paired. -/
theorem paired_erase {α β : Type} (ids : List α) (names : List β) (j : Nat)
    (h : ids.length = names.length) :
    (ids.eraseIdx j).length = (names.eraseIdx j).length := by
  simp [List.length_eraseIdx, h]

/-! ## Night light in one pass

KWin 6.8 composites into the night description `B` and its output
pipeline then takes each pixel from `B` to the encoding `E`, absolute
colorimetric (`DrmOutput::applyNightLight`, `PreferAccuracy`: a shadow
buffer and a second full-screen pass). `B` and `E` have the same primaries,
so `E⁻¹B` is diagonal with positive entries `d`; with a pure power transfer
function the encoded map is `e ↦ k·e` per channel, `k = d^(1/γ) ≥ 0`.
Caelum folds that step into each element's conversion
(`Params::through`). That is the same image when the step commutes with
what happens between the two passes: clamping at black, and blending in
encoded values. Integers stand for the scaled fixed-point values; the
power-law step (`(d·e^γ)^(1/γ) = d^(1/γ)·e` for `d, e ≥ 0`) is on paper.
-/

namespace NightLight

/-- Blending (weights `w₁`, `w₂`, scaled) commutes with the per-channel
    scale: blending then scaling is scaling then blending. -/
theorem blend_commutes (k a b w₁ w₂ : Int) :
    k * (w₁ * a + w₂ * b) = w₁ * (k * a) + w₂ * (k * b) := by
  rw [Int.mul_add, Int.mul_left_comm k w₁ a, Int.mul_left_comm k w₂ b]

/-- Clamping at black commutes with a scale `k ≥ 0`. -/
theorem clamp_commutes (k x : Int) (hk : 0 ≤ k) :
    max 0 (k * x) = k * max 0 x := by
  by_cases hx : 0 ≤ x
  · have : 0 ≤ k * x := Int.mul_nonneg hk hx
    rw [Int.max_eq_right this, Int.max_eq_right hx]
  · have hx' : x ≤ 0 := by omega
    have : k * x ≤ 0 := Int.mul_nonpos_of_nonneg_of_nonpos hk hx'
    rw [Int.max_eq_left this, Int.max_eq_left hx', Int.mul_zero]

/-- The boundary: a step that is not linear in encoded values does not
    commute with blending. KWin's transfer functions put black at
    0.01 nits; the encoded step is then `e ↦ (k·e^γ + c)^(1/γ)`, `c ≠ 0`.
    Here its simplest shadow, `e ↦ k·e + c` on a blend whose weights do
    not sum to one, already differs (with weights summing to one an
    affine step would commute; the offset step is not affine). The size
    measured in §7: at most 2.7 codes, on translucent pixels only. -/
theorem offset_breaks_blending :
    ∃ (k c a b w₁ w₂ : Int),
      k * (w₁ * a + w₂ * b) + c ≠ w₁ * (k * a + c) + w₂ * (k * b + c) :=
  ⟨1, 1, 0, 0, 1, 1, by decide⟩

end NightLight

end SystemSettings
