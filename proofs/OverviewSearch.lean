/-
  Overview search.
  Checked with `lean OverviewSearch.lean` (core Lean 4).
-/

namespace OverviewSearch

/-! ## S1. Appending to the query only narrows the matches.

A caption that contains `q ++ r` contains `q`: filtering only the previous
matches would be exact for appended text. It needs the previous query and
matches as state and fails on deletion, so the filter runs from scratch. -/

theorem prefix_narrows (s q r : List Char) (h : (q ++ r) <:+: s) : q <:+: s :=
  List.IsInfix.trans (List.prefix_append q r).isInfix h

/-! ## S2. The newest query decides what is shown.

`shown` keeps the newest serial's reply: a reply whose serial is not the
newest asked is dropped, so whatever order replies come in, the list shown
once the newest reply has come is that reply. -/

structure Reply where
  serial : Nat
  rows : List String

def accept (newest : Nat) (cur : Option Reply) (r : Reply) : Option Reply :=
  if r.serial = newest then some r else cur

def shown (newest : Nat) (rs : List Reply) : Option Reply :=
  rs.foldl (accept newest) none

theorem fold_accept (newest : Nat) (r : Reply) (hr : r.serial = newest) :
    ∀ (rs : List Reply) (acc : Option Reply), (∀ x ∈ rs, x.serial = newest → x = r) →
      (r ∈ rs → rs.foldl (accept newest) acc = some r) ∧
      (acc = some r → rs.foldl (accept newest) acc = some r) := by
  intro rs
  induction rs with
  | nil => intro acc _; exact ⟨fun h => absurd h List.not_mem_nil, id⟩
  | cons x xs ih =>
    intro acc hu
    have hu' : ∀ y ∈ xs, y.serial = newest → y = r :=
      fun y hy => hu y (List.mem_cons_of_mem x hy)
    simp only [List.foldl_cons]
    by_cases hx : x.serial = newest
    · have hxr : x = r := hu x List.mem_cons_self hx
      have hstep : accept newest acc x = some r := by
        subst hxr; simp [accept, hx]
      rw [hstep]
      exact ⟨fun _ => (ih (some r) hu').2 rfl, fun _ => (ih (some r) hu').2 rfl⟩
    · have hstep : accept newest acc x = acc := by simp [accept, hx]
      rw [hstep]
      refine ⟨fun hm => ?_, (ih acc hu').2⟩
      rcases List.mem_cons.mp hm with he | he
      · exact absurd (he ▸ hr) hx
      · exact (ih acc hu').1 he

theorem latest_wins (newest : Nat) (rs : List Reply) (r : Reply)
    (hr : r.serial = newest) (huniq : ∀ x ∈ rs, x.serial = newest → x = r)
    (hmem : r ∈ rs) : shown newest rs = some r :=
  (fold_accept newest r hr rs none huniq).1 hmem

end OverviewSearch
