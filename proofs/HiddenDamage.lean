/-!
# Damage behind an opaque region may be left out

The damage tracker (`vendor/smithay`, `damage_output_internal`, patched by
`smithay-hidden-damage.patch`) drops the part of an element's damage that
lies behind the opaque regions of the elements above it. This file shows,
for one pixel, that nothing visible is lost.

Everything is about a single pixel `x`. A frame is the list of the layers
that cover `x`, top first. The tracker compares a frame with the last one it
stored; a layer whose place, size, alpha or position in the stack changed
damages its old and new geometry whole, as before, so where `x` is not
damaged by that rule the two frames have the same layers in the same order.
What may still differ is each layer's content, its solidity and what it
declares opaque.

Lean 4.37.1, core only, no `sorry`.
-/

namespace HiddenDamage

/-- One layer at `x`: what it shows, whether that pixel is solid, whether
the client declared it opaque (the renderer then draws it without blending),
and whether the commits since the stored frame damaged it. -/
structure Layer (V : Type) where
  ink : V
  solid : Bool
  opaq : Bool
  dmg : Bool

variable {V : Type}

/-- Whether the layer hides what is below it at `x`. -/
def Layer.hides (l : Layer V) : Bool := l.solid || l.opaq

/-- What the pixel shows: every layer down to the first that hides. -/
def shown : List (Layer V) → List V
  | [] => []
  | l :: ls => l.ink :: if l.hides then [] else shown ls

/-- The tracker's damage at `x` with the patch: a damaged layer with no
declared opaque region above it. -/
def seen : List (Layer V) → Bool
  | [] => false
  | l :: ls => l.dmg || (!l.opaq && seen ls)

/-- The damage before the patch: any damaged layer. -/
def any : List (Layer V) → Bool
  | [] => false
  | l :: ls => l.dmg || any ls

/-- Frame `L` against the stored frame `M` where no layer moved and no
opaque region over `x` was withdrawn (both damage `x` whole, unchanged by
the patch):
* a layer that is not damaged shows the same;
* a region withdrawn would be damage, so `M` opaque gives `L` opaque;
* a region newly declared lies over a solid pixel, or comes with damage. -/
inductive Quiet : List (Layer V) → List (Layer V) → Prop
  | nil : Quiet [] []
  | cons {l m : Layer V} {ls ms : List (Layer V)} :
      (l.dmg = false → l.ink = m.ink ∧ l.solid = m.solid) →
      (m.opaq = true → l.opaq = true) →
      (l.opaq = true → m.opaq = true ∨ l.dmg = true ∨ l.solid = true) →
      Quiet ls ms → Quiet (l :: ls) (m :: ms)

/-- H1: where the patched tracker reports no damage, the pixel shows what
the stored frame shows. -/
theorem unseen_is_unchanged {L M : List (Layer V)} (h : Quiet L M)
    (hs : seen L = false) : shown L = shown M := by
  induction h with
  | nil => rfl
  | @cons l m ls ms same kept new _ ih =>
    simp only [seen, Bool.or_eq_false_iff, Bool.and_eq_false_iff] at hs
    obtain ⟨hd, rest⟩ := hs
    obtain ⟨hink, hsolid⟩ := same hd
    simp only [shown, hink]
    cases ho : l.opaq with
    | true =>
      have hm : m.hides = true := by
        rcases new ho with h | h | h
        · simp [Layer.hides, h]
        · simp [hd] at h
        · simp [Layer.hides, ← hsolid, h]
      have hl : l.hides = true := by simp [Layer.hides, ho]
      simp [hl, hm]
    | false =>
      have hmo : m.opaq = false := by
        cases hm : m.opaq with
        | false => rfl
        | true => have := kept hm; simp [ho] at this
      have hh : l.hides = m.hides := by simp [Layer.hides, ho, hmo, hsolid]
      rw [hh]
      cases m.hides with
      | true => rfl
      | false =>
        have : seen ls = false := by
          rcases rest with h | h
          · simp [ho] at h
          · exact h
        simp [ih this]

/-- H2: the patch only removes damage. -/
theorem seen_le_any (L : List (Layer V)) (h : seen L = true) : any L = true := by
  induction L with
  | nil => simp [seen] at h
  | cons l ls ih =>
    simp only [seen, any, Bool.or_eq_true, Bool.and_eq_true] at *
    rcases h with h | ⟨_, h⟩
    · exact .inl h
    · exact .inr (ih h)

/-- One frame at `x`: what the screen shows and the frame the tracker keeps.
`moved` is the damage the patch leaves alone (a layer moved, appeared or
went, or an opaque region was withdrawn). When nothing at all is damaged the
tracker keeps its stored frame. `elsewhere`: something else on the output is
damaged, so the frame is stored though `x` is not repainted. -/
def step (s : List V × List (Layer V)) (moved elsewhere : Bool) (L : List (Layer V)) :
    List V × List (Layer V) :=
  if moved || seen L then (shown L, L)
  else if elsewhere then (s.1, L)
  else s

/-- H3: if the screen shows the stored frame, then after any frame it shows
that frame, and again what is stored: so it does after every frame. -/
theorem screen_is_right (s : List V × List (Layer V)) (moved elsewhere : Bool)
    (L : List (Layer V)) (hs : s.1 = shown s.2) (hq : moved = false → Quiet L s.2) :
    (step s moved elsewhere L).1 = shown L ∧
      (step s moved elsewhere L).1 = shown (step s moved elsewhere L).2 := by
  unfold step
  by_cases h : (moved || seen L) = true
  · simp [h]
  · have h' : moved = false ∧ seen L = false := by
      cases moved <;> cases hh : seen L <;> simp_all
    have he : s.1 = shown L := by rw [hs, unseen_is_unchanged (hq h'.1) h'.2]
    simp only [h'.1, h'.2, Bool.or_self, Bool.false_eq_true, ite_false]
    cases elsewhere with
    | true => simp [he]
    | false => exact ⟨by simpa using he, by simpa using hs⟩

end HiddenDamage
