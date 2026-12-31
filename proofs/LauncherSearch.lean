/-
  Caelum: launcher search (L1, L2, L3).

  Core Lean 4 only (no Mathlib). Check with
    lean proofs/LauncherSearch.lean
-/

namespace LauncherSearch

/-! ## L1. KRunner's duplicate rule (`RunnerContextPrivate::addMatch`)

  The state is the match list and `uniqueIds` (id ↦ the match first stored
  under it). The program never updates `uniqueIds` when a weak match is
  replaced, so neither does the model. Matches of runners without unique
  results are always appended. -/

structure M where
  id : Nat
  unique : Bool
  weak : Bool
  runner : Nat
deriving DecidableEq, Repr

def add (s : List M × List M) (m : M) : List M × List M :=
  if m.unique then
    match s.2.find? (fun e => e.id == m.id) with
    | some e => if e.weak then (s.1.erase e ++ [m], s.2) else s
    | none => (s.1 ++ [m], s.2 ++ [m])
  else (s.1 ++ [m], s.2)

def run (l : List M) : List M := (l.foldl add ([], [])).1

/-- L1a. A strong unique match and a weak unique match with the same id
    (the application and "Run <command>", both `exec://<path>`) leave the
    strong one, whichever arrives first. Kickoff is deterministic here, so
    Caelum must give exactly this. -/
theorem strong_weak (s w : M) (hid : w.id = s.id) (hs : s.unique = true)
    (hsw : s.weak = false) (hw : w.unique = true) (hww : w.weak = true) :
    run [s, w] = [s] ∧ run [w, s] = [s] := by
  constructor
  · simp [run, add, hs, hw, hid, hsw]
  · simp [run, add, hs, hw, hid, hww]

/-- L1b. Two weak unique matches with the same id: the survivor depends on
    arrival order (thread timing in KRunner). Caelum fixes the order by
    runner rank, which is one of Kickoff's possible outcomes. -/
theorem weak_weak_order_dependent :
    let a : M := ⟨7, true, true, 1⟩
    let b : M := ⟨7, true, true, 2⟩
    run [a, b] = [b] ∧ run [b, a] = [a] ∧ run [a, b] ≠ run [b, a] := by
  decide

/-- L1c. Two strong unique matches with the same id: the first wins, so
    this too depends on arrival order. -/
theorem strong_strong_order_dependent :
    let a : M := ⟨7, true, false, 1⟩
    let b : M := ⟨7, true, false, 2⟩
    run [a, b] = [a] ∧ run [b, a] = [b] := by
  decide

/-! ## L2. Ordering is independent of arrival order once ties are broken

  `ins` puts an element before the first one with a larger or equal key;
  `sortK` sorts by repeated insertion. The program sorts with a total
  comparator (favourite index, category relevance, runner rank, relevance,
  text, id), which has no ties between distinct matches; here that is an
  injective key. -/

section Order
variable {α : Type} (k : α → Nat)

def ins (a : α) : List α → List α
  | [] => [a]
  | x :: xs => if k a ≤ k x then a :: x :: xs else x :: ins a xs

def sortK (l : List α) : List α := l.foldr (ins k) []

theorem ins_comm (a b : α) (hab : k a ≠ k b) :
    ∀ l : List α, ins k a (ins k b l) = ins k b (ins k a l) := by
  intro l
  induction l with
  | nil =>
    by_cases h : k a ≤ k b
    · have h' : ¬ k b ≤ k a := by omega
      simp [ins, h, h']
    · have h' : k b ≤ k a := by omega
      simp [ins, h, h']
  | cons x xs ih =>
    by_cases hb : k b ≤ k x <;> by_cases ha : k a ≤ k x
    · by_cases h : k a ≤ k b
      · have h' : ¬ k b ≤ k a := by omega
        simp [ins, ha, hb, h, h']
      · have h' : k b ≤ k a := by omega
        simp [ins, ha, hb, h, h']
    · have h : ¬ k a ≤ k b := by omega
      simp [ins, ha, hb, h]
    · have h : ¬ k b ≤ k a := by omega
      simp [ins, ha, hb, h]
    · simp [ins, ha, hb, ih]

/-- L2a. With no ties, any arrival order gives the same list. -/
theorem sortK_perm (hk : ∀ a b : α, k a = k b → a = b) {l₁ l₂ : List α}
    (p : l₁.Perm l₂) : sortK k l₁ = sortK k l₂ := by
  induction p with
  | nil => rfl
  | cons x _ ih => simp [sortK] at *; rw [ih]
  | swap x y l =>
    simp only [sortK, List.foldr]
    by_cases h : x = y
    · subst h; rfl
    · have : k y ≠ k x := fun e => h (hk _ _ e).symm
      exact ins_comm k y x this _
  | trans _ _ ih₁ ih₂ => exact ih₁.trans ih₂

/-- L2b. Inserting a late batch into the sorted early results gives the
    same list as sorting everything at once: D-Bus results can be merged
    as they come. -/
theorem merge_late (hk : ∀ a b : α, k a = k b → a = b) (early late : List α) :
    late.foldr (ins k) (sortK k early) = sortK k (early ++ late) := by
  have h1 : sortK k (late ++ early) = late.foldr (ins k) (sortK k early) := by
    simp [sortK, List.foldr_append]
  rw [← h1]
  exact sortK_perm k hk List.perm_append_comm

end Order

/-! ## L3. The bitap clamp breaks prefix pruning at one letter

  The services runner calls bitap with distance `min 1 (len - 1)`. A
  reference approximate-substring matcher (Sellers: the pattern against any
  substring of the text, Levenshtein distance) shows that the one-letter
  query "b" fails on "xa" while its extension "ba" matches it. So the
  candidates of a one-letter query are not a superset of the next
  query's, and pruning may start only from two letters. Letters are
  numbers here. -/

def stepAux (c : Nat) : List Nat → List Nat → Nat → Nat → List Nat
  | [], _, _, _ => []
  | _ :: _, [], _, _ => []
  | pc :: ps, o :: os, oldPrev, newPrev =>
    let v := min (min (o + 1) (newPrev + 1)) (oldPrev + (if pc = c then 0 else 1))
    v :: stepAux c ps os o v

/-- The next DP column after one more text letter (row 0 is free: the
    match may start anywhere). -/
def step (p : List Nat) (c : Nat) : List Nat → List Nat
  | [] => []
  | o0 :: os => 0 :: stepAux c p os o0 0

def lastOr (l : List Nat) : Nat := l.getLast?.getD 0

/-- The least distance of `p` to a substring of `t`. -/
def best (p t : List Nat) : Nat :=
  let init := List.range (p.length + 1)
  (t.foldl (fun (acc : List Nat × Nat) c =>
      let col := step p c acc.1
      (col, min acc.2 (lastOr col))) (init, lastOr init)).2

def clamped (p t : List Nat) : Bool := best p t ≤ min 1 (p.length - 1)

-- b = 2, x = 24, a = 1
theorem clamp_breaks_pruning :
    clamped [2] [24, 1] = false ∧ clamped [2, 1] [24, 1] = true := by
  decide

end LauncherSearch
