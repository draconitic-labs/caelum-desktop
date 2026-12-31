/-!
# KWin window rules and stacking layers in Caelum

Lean 4.36.0, core only (no
Mathlib). Check with `lean proofs/WindowRules.lean`
(exit 0, no `sorry`, no axioms beyond Lean's own).

Each block names the program expression it justifies and the decision it
supports. KWin references are to KWin 6.8.4 (`src/rules.{h,cpp}`,
`src/layers.cpp`, `src/x11window.cpp`).
-/

namespace WindowRules

/-! ## R1. Rule resolution: only the first deciding rule matters

KWin (`rules.cpp`, `CHECK_RULE`): for one property, the rules matching a
window are tried in order; rule `i` changes the value when its type
applies (`checkSetRule`), and the search **stops at the first rule whose
type is not Unused** (`checkSetStop`), whether it applied or not.

Program: `wm/window_rules.rs`, `resolve`: find the first matching rule that
sets the property, then apply its mode. Decision: rules are compiled once
per config load, and a query is one scan to the first decider; nothing
else in the list is read. -/

/-- KWin's rule types (`rules.h`). `Unused` is modelled as `none`. -/
inductive Mode where
  | dontAffect | force | apply | remember | applyNow | forceTemporarily
  deriving DecidableEq

/-- `checkSetRule`: does a rule of this type change the value now? -/
def applies : Mode → Bool → Bool
  | .force, _ | .applyNow, _ | .forceTemporarily, _ => true
  | .apply, init | .remember, init => init
  | .dontAffect, _ => false

/-- KWin's loop over the matching rules for one property. -/
def check {α : Type} : List (Option (Mode × α)) → Bool → α → α
  | [], _, a => a
  | none :: rs, init, a => check rs init a
  | some (m, v) :: _, init, a => if applies m init then v else a

/-- The first rule that sets the property. -/
def firstSome {β : Type} : List (Option β) → Option β
  | [] => none
  | none :: rs => firstSome rs
  | some b :: _ => some b

/-- Caelum's `resolve`: apply the first decider, if any. -/
def resolve {α : Type} (rs : List (Option (Mode × α))) (init : Bool) (a : α) : α :=
  match firstSome rs with
  | none => a
  | some (m, v) => if applies m init then v else a

/-- The scan to the first decider computes exactly KWin's loop. -/
theorem resolve_eq_check {α : Type} (rs : List (Option (Mode × α))) (init : Bool) (a : α) :
    resolve rs init a = check rs init a := by
  induction rs with
  | nil => rfl
  | cons r rs ih =>
    cases r with
    | none => simp only [resolve, firstSome, check] at *; exact ih
    | some p => obtain ⟨m, v⟩ := p; simp [resolve, firstSome, check]

/-- Boundary 1: a DontAffect rule shadows a later Force rule. Importing a
rule's DontAffect entries is therefore not optional. -/
theorem dontAffect_shadows {α : Type} (x y a : α) (init : Bool) :
    check [some (.dontAffect, x), some (.force, y)] init a = a := by
  simp [check, applies]

/-- Boundary 2: after mapping (`init = false`), an "apply initially" rule
still stops the search, so a later Force rule for the same property does
not apply. Re-evaluating rules on reload must keep this. -/
theorem apply_shadows_after_map {α : Type} (x y a : α) :
    check [some (.apply, x), some (.force, y)] false a = a := by
  simp [check, applies]

/-- A rule that does not set the property can be dropped (or kept) without
changing the result: the importer may drop properties Caelum does not
support without affecting the ones it does. -/
theorem check_drop_none {α : Type} (l₁ l₂ : List (Option (Mode × α))) (init : Bool) (a : α) :
    check (l₁ ++ none :: l₂) init a = check (l₁ ++ l₂) init a := by
  induction l₁ with
  | nil => simp [check]
  | cons r rs ih =>
    cases r with
    | none => simp only [List.cons_append, check]; exact ih
    | some p => obtain ⟨m, v⟩ := p; simp [check]

/-- Boundary 3: dropping a whole rule that matches and sets the property
does change the result. So a rule with a matcher Caelum cannot evaluate is
reported, not silently imported without that matcher or dropped. -/
theorem drop_decider_changes :
    check [some (.force, (1 : Nat)), some (.force, 2)] false 0 ≠
      check [some (.force, (2 : Nat))] false 0 := by
  decide

/-- The user's rules: keep-above "apply initially" gives `true` when the
companion is managed, and leaves the user's later choice alone. -/
theorem keep_above_once :
    check [some (.apply, true)] true false = true ∧
      check [some (.apply, true)] false false = false := by
  decide

/-! ## S1. Stacking: a stable sort by layer is KWin's bucket order

KWin (`layers.cpp`, `constrainedStackingOrder`): windows are put in one
bucket per layer, each bucket in the unconstrained (raise) order, and the
buckets are concatenated bottom layer first.

Program: `wm/stacking.rs`, `constrained`: the shown windows in raise order,
sorted with Rust's stable `sort_by_key` on the layer. A stable sort's result
is (i) sorted by key and (ii) keeps the relative order of equal keys, i.e.
its filter to each key equals the input's filter (Rust std's guarantee:
"This sort is stable"). We prove that (i) and (ii) pin the list down
uniquely, so any stable sort gives KWin's bucket order. -/

/-- KWin's construction: concatenate the per-layer filters, layers `0..n`. -/
def buckets {α : Type} (f : α → Nat) : Nat → List α → List α
  | 0, _ => []
  | n + 1, l => buckets f n l ++ l.filter (fun x => f x == n)

/-- Two lists sorted by `f` with the same filter for every key are equal. -/
theorem sorted_filters_unique {α : Type} (f : α → Nat) :
    ∀ (l₁ l₂ : List α),
      l₁.Pairwise (fun a b => f a ≤ f b) → l₂.Pairwise (fun a b => f a ≤ f b) →
      (∀ k, l₁.filter (fun x => f x == k) = l₂.filter (fun x => f x == k)) → l₁ = l₂ := by
  intro l₁
  induction l₁ with
  | nil =>
    intro l₂ _ _ hf
    cases l₂ with
    | nil => rfl
    | cons b t =>
      have := hf (f b)
      simp at this
  | cons a t₁ ih =>
    intro l₂ h₁ h₂ hf
    cases l₂ with
    | nil =>
      have := hf (f a)
      simp at this
    | cons b t₂ =>
      rw [List.pairwise_cons] at h₁ h₂
      -- `b` occurs in `a :: t₁` (same filter at key `f b`), so `f a ≤ f b`.
      have hab : f a ≤ f b := by
        have hk := hf (f b)
        have hb : b ∈ (b :: t₂).filter (fun x => f x == f b) := by simp
        rw [← hk] at hb
        simp only [List.mem_filter, List.mem_cons] at hb
        rcases hb.1 with h | h
        · subst h; exact Nat.le_refl _
        · exact h₁.1 b h
      have hba : f b ≤ f a := by
        have hk := hf (f a)
        have ha : a ∈ (a :: t₁).filter (fun x => f x == f a) := by simp
        rw [hk] at ha
        simp only [List.mem_filter, List.mem_cons] at ha
        rcases ha.1 with h | h
        · subst h; exact Nat.le_refl _
        · exact h₂.1 a h
      have hfab : f a = f b := Nat.le_antisymm hab hba
      have hk := hf (f a)
      simp only [List.filter_cons, beq_self_eq_true, ite_true, hfab] at hk
      simp only [← hfab, List.cons.injEq] at hk
      obtain ⟨rfl, -⟩ := hk
      congr 1
      apply ih t₂ h₁.2 h₂.2
      intro k
      have := hf k
      by_cases hk : f a = k
      · subst hk
        simp only [List.filter_cons, beq_self_eq_true, ite_true, List.cons.injEq] at this
        exact this.2
      · have hk' : (f a == k) = false := by simp [hk]
        simpa [List.filter_cons, hk'] using this

/-- KWin's buckets are sorted by layer. -/
theorem buckets_sorted {α : Type} (f : α → Nat) (l : List α) :
    ∀ n, (buckets f n l).Pairwise (fun a b => f a ≤ f b) := by
  intro n
  induction n with
  | zero => simp [buckets]
  | succ n ih =>
    simp only [buckets]
    rw [List.pairwise_append]
    refine ⟨ih, ?_, ?_⟩
    · apply List.pairwise_of_forall_mem_list
      intro a ha b hb
      simp only [List.mem_filter, beq_iff_eq] at ha hb
      omega
    · intro a ha b hb
      have hlt : ∀ m, ∀ x ∈ buckets f m l, f x < m := by
        intro m
        induction m with
        | zero => simp [buckets]
        | succ m ihm =>
          intro x hx
          simp only [buckets, List.mem_append, List.mem_filter, beq_iff_eq] at hx
          rcases hx with hx | hx
          · have := ihm x hx; omega
          · omega
      have := hlt n a ha
      simp only [List.mem_filter, beq_iff_eq] at hb
      omega

/-- KWin's buckets keep each layer's raise order. -/
theorem buckets_filter {α : Type} (f : α → Nat) (l : List α) (k : Nat) :
    ∀ n, (buckets f n l).filter (fun x => f x == k) =
      if k < n then l.filter (fun x => f x == k) else [] := by
  intro n
  induction n with
  | zero => simp [buckets]
  | succ n ih =>
    simp only [buckets, List.filter_append, ih, List.filter_filter]
    by_cases hkn : k = n
    · subst hkn
      have h1 : (fun x => (f x == k && f x == k)) = (fun x => f x == k) := by
        funext x; cases f x == k <;> rfl
      simp
    · have h1 : (fun x => (f x == k && f x == n)) = (fun _ => false) := by
        funext x
        cases h : f x == k
        · rfl
        · simp only [beq_iff_eq] at h; simp [h, hkn]
      by_cases hlt : k < n
      · have : k < n + 1 := by omega
        simp [h1, hlt, this]
      · have : ¬ k < n + 1 := by omega
        simp [h1, hlt, this]

/-- Any stable sort by layer of the raise order is KWin's constrained order
(transient constraints aside): the premises are exactly what Rust's stable
`sort_by_key` guarantees. -/
theorem stable_sort_is_kwin {α : Type} (f : α → Nat) (l s : List α) (n : Nat)
    (hn : ∀ x ∈ l, f x < n)
    (hsorted : s.Pairwise (fun a b => f a ≤ f b))
    (hstable : ∀ k, s.filter (fun x => f x == k) = l.filter (fun x => f x == k)) :
    s = buckets f n l := by
  apply sorted_filters_unique f s (buckets f n l) hsorted (buckets_sorted f l n)
  intro k
  rw [hstable, buckets_filter]
  split
  · rfl
  · rw [List.filter_eq_nil_iff]
    intro x hx
    have := hn x hx
    simp only [beq_iff_eq]
    omega

/-! ## S2. Panels: one cut in the stacking order

KWin puts layer-shell Top surfaces (the panel) in AboveLayer, the layer of
kept-above windows, ordered with them by raise order. Caelum draws a
panel block, not a window, so it records the panel's raise as a stamp `p`;
every window carries the stamp of its last raise (`wm/stacking.rs`).

Program: `wm/stacking.rs` `above_panels`, used by `render.rs`
`output_elements`/`windows` and `input.rs` `under`: walking the windows
top first, the panels go in once, before the first window that is not
above them. Decision: one cut is enough, and it is computed only when the
stacking changes, not per frame. -/

/-- In a list sorted by a relation along which `P` is monotone, the
elements satisfying `P` form a suffix: one cut separates them. -/
theorem suffix_of_monotone {α : Type} (R : α → α → Prop) (P : α → Bool)
    (mono : ∀ a b, R a b → P a = true → P b = true) :
    ∀ l : List α, l.Pairwise R → l = l.filter (fun x => !P x) ++ l.filter P := by
  intro l
  induction l with
  | nil => intro; rfl
  | cons a t ih =>
    intro h
    rw [List.pairwise_cons] at h
    cases hp : P a
    · simp only [List.filter_cons, hp, Bool.not_false, ite_true, List.cons_append]
      simp only [Bool.false_eq_true, ite_false]
      exact congrArg (a :: ·) (ih h.2)
    · have hall : ∀ x ∈ t, P x = true := fun x hx => mono a x (h.1 x hx) hp
      have h1 : t.filter (fun x => !P x) = [] := by
        rw [List.filter_eq_nil_iff]; intro x hx; simp [hall x hx]
      have h2 : t.filter P = t := List.filter_eq_self.mpr hall
      simp [hp, h1, h2]

/-- Lexicographic order on (layer, stamp). -/
def lex {α : Type} (f g : α → Nat) (a b : α) : Prop :=
  f a < f b ∨ (f a = f b ∧ g a ≤ g b)

/-- A list sorted by layer whose every layer is in stamp order is sorted
by (layer, stamp). -/
theorem lex_of_layers {α : Type} (f g : α → Nat) :
    ∀ s : List α, s.Pairwise (fun a b => f a ≤ f b) →
      (∀ k, (s.filter (fun x => f x == k)).Pairwise (fun a b => g a ≤ g b)) →
      s.Pairwise (lex f g) := by
  intro s
  induction s with
  | nil => intros; exact List.Pairwise.nil
  | cons a t ih =>
    intro hs hk
    rw [List.pairwise_cons] at hs
    rw [List.pairwise_cons]
    constructor
    · intro b hb
      have hab := hs.1 b hb
      by_cases heq : f a = f b
      · right
        refine ⟨heq, ?_⟩
        have := hk (f a)
        simp only [List.filter_cons, beq_self_eq_true, ite_true, List.pairwise_cons] at this
        apply this.1
        simp [List.mem_filter, hb, heq]
      · left; omega
    · apply ih hs.2
      intro k
      have := hk k
      apply List.Pairwise.sublist _ this
      apply List.Sublist.filter
      exact List.Sublist.cons a (List.Sublist.refl t)

/-- The panels' cut: windows above the panel block (layer above
AboveLayer `A`, or in AboveLayer and raised after the panel) form a suffix
of the stacking order, provided the raise order is in stamp order (each
raise takes a fresh, larger stamp) and the stacking order is a stable sort
of it by layer. -/
theorem panel_cut {α : Type} (f g : α → Nat) (A p : Nat) (u s : List α)
    (hu : u.Pairwise (fun a b => g a ≤ g b))
    (hsorted : s.Pairwise (fun a b => f a ≤ f b))
    (hstable : ∀ k, s.filter (fun x => f x == k) = u.filter (fun x => f x == k)) :
    let above := fun x => decide (A < f x) || (f x == A && decide (p < g x))
    s = s.filter (fun x => !above x) ++ s.filter above := by
  intro above
  apply suffix_of_monotone (lex f g) above _ s
  · apply lex_of_layers f g s hsorted
    intro k
    rw [hstable k]
    exact hu.filter _
  · intro a b hab ha
    simp only [above, Bool.or_eq_true, decide_eq_true_eq, Bool.and_eq_true, beq_iff_eq] at ha ⊢
    unfold lex at hab
    omega

/-- The user's scene, top of the stack last. Layers: Normal 2, Above 3,
Active 5. Stamps: the panel was raised at 1; the dashboard (forced Normal,
active and fullscreen) at 4; the companion (kept above) at 3. The cut puts
the panel between the companion and the dashboard: from the top,
companion, panel, dashboard. -/
theorem scene :
    let dash := (2, 4); let comp := (3, 3)
    let above := fun (x : Nat × Nat) => decide (3 < x.1) || (x.1 == 3 && decide (1 < x.2))
    ([dash, comp].filter (fun x => !above x), [dash, comp].filter above) = ([dash], [comp]) := by
  decide

/-- Without the layer rule the active fullscreen dashboard is ActiveLayer
(5): it goes above the panel and above the kept-above companion. -/
theorem without_layer_rule :
    let dash := (5, 4); let comp := (3, 3)
    let above := fun (x : Nat × Nat) => decide (3 < x.1) || (x.1 == 3 && decide (1 < x.2))
    ([comp, dash].filter (fun x => !above x), [comp, dash].filter above) = ([], [comp, dash]) := by
  decide

/-! ## S3. A forced minimum size wins over the client's maximum

KWin (`x11window.cpp` `constrainClientSize`): `w = min(max, w)` then
`w = max(min, w)`, so the minimum wins when a forced minimum exceeds the
client's maximum (and Xdg windows expand max to min).

Program: `wm/grabs.rs` resize clamps `min(hi, max(lo, v))`, the maximum
last. `wm/window_rules.rs` returns the limits with the maximum expanded to
the minimum; the theorem shows that makes the two orders agree. -/

/-- With `hi` expanded to at least `lo`, Caelum's clamp is KWin's. -/
theorem clamp_agrees (v lo hi : Nat) :
    min (max hi lo) (max lo v) = max lo (min hi v) := by
  omega

/-- Boundary: without the expansion they differ (client max 200 under a
forced min 240: KWin gives 240, max-last gives 200). -/
theorem clamp_order_matters : min 200 (max 240 300) ≠ max 240 (min 200 300) := by
  decide

end WindowRules
