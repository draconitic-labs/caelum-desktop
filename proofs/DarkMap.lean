/-
Dark map leftovers (road and water names, buildings, a keyless
fallback). Core Lean 4 only. Check: `lean proofs/DarkMap.lean`.

1. Anchors: a line label's anchor belongs to the one raster tile (a
   quadrant of its vector tile) whose half-open square holds it, as
   MapLibre keeps an anchor only when `0 ≤ x < extent`. So no label is
   drawn twice by the four tiles that share a vector tile, and none is lost.
2. Collision: greedy placement of multi-box items (a line label is one box
   per glyph) keeps items whose boxes meet no kept box; kept items are
   pairwise apart, and an item is dropped only because of an item placed
   before it (priority is respected).
3. Spacing: MapLibre's widening rule leaves at least a quarter of the
   style's spacing between the edges of neighbouring labels.
-/

/-! ## 1. Anchors: the half-open quadrant test is a partition -/

/-- The quadrant (column or row) an anchor coordinate falls in: `[q·n, (q+1)·n)`. -/
def inCell (n q x : Nat) : Prop := q * n ≤ x ∧ x < (q + 1) * n

/-- Every coordinate lies in the cell `x / n`. -/
theorem in_own_cell (n x : Nat) (hn : 0 < n) : inCell n (x / n) x := by
  constructor
  · exact Nat.div_mul_le_self x n
  · have h := Nat.lt_div_mul_add (a := x) hn
    rw [Nat.add_mul, Nat.one_mul]
    exact h

/-- And in no other: two cells holding the same coordinate are the same
cell. So each anchor is drawn by exactly one raster tile. -/
theorem cell_unique (n q q' x : Nat) (h : inCell n q x) (h' : inCell n q' x) : q = q' := by
  rcases h with ⟨a, b⟩
  rcases h' with ⟨c, d⟩
  rw [Nat.add_mul, Nat.one_mul] at b d
  rcases Nat.lt_trichotomy q q' with hlt | heq | hgt
  · -- q + 1 ≤ q', so x < (q+1)·n ≤ q'·n ≤ x
    have : (q + 1) * n ≤ q' * n := Nat.mul_le_mul_right n hlt
    rw [Nat.add_mul, Nat.one_mul] at this
    omega
  · exact heq
  · have : (q' + 1) * n ≤ q * n := Nat.mul_le_mul_right n hgt
    rw [Nat.add_mul, Nat.one_mul] at this
    omega

/-- The boundary case the filter decides: an anchor exactly on the shared
edge `x = n` (256 px) belongs to the right-hand tile only. -/
example : inCell 256 1 256 ∧ ¬ inCell 256 0 256 := by
  unfold inCell; omega

/-! ## 2. Greedy placement of multi-box items -/

/-- A box `[x0, x1) × [y0, y1)` in screen pixels (integers suffice for the
order argument; the code compares floats with the same strict tests). -/
structure Box where
  x0 : Int
  y0 : Int
  x1 : Int
  y1 : Int

/-- Two boxes overlap unless one lies wholly to one side of the other;
`vector::place`'s test, with touching edges apart. -/
def overlap (a b : Box) : Prop := ¬ (a.x1 ≤ b.x0 ∨ b.x1 ≤ a.x0 ∨ a.y1 ≤ b.y0 ∨ b.y1 ≤ a.y0)

instance (a b : Box) : Decidable (overlap a b) := by unfold overlap; infer_instance

theorem overlap_comm (a b : Box) : overlap a b ↔ overlap b a := by
  unfold overlap; constructor <;> intro h c <;> apply h <;> omega

/-- An item (a label): its boxes. -/
abbrev Item := List Box

/-- Items clash when some box of one overlaps some box of the other. -/
def clash (a b : Item) : Prop := ∃ x ∈ a, ∃ y ∈ b, overlap x y

instance (a b : Item) : Decidable (clash a b) := by unfold clash; infer_instance

theorem clash_comm (a b : Item) : clash a b ↔ clash b a := by
  unfold clash
  constructor
  · rintro ⟨x, hx, y, hy, h⟩; exact ⟨y, hy, x, hx, (overlap_comm x y).1 h⟩
  · rintro ⟨x, hx, y, hy, h⟩; exact ⟨y, hy, x, hx, (overlap_comm x y).1 h⟩

/-- The greedy pass in priority order: `kept` so far, then the rest. -/
def place : List Item → List Item → List Item
  | kept, [] => kept
  | kept, i :: rest =>
    if kept.any (fun k => decide (clash i k)) then place kept rest
    else place (kept ++ [i]) rest

/-- Pairwise apart: no two kept items clash. -/
def apart (l : List Item) : Prop := l.Pairwise (fun a b => ¬ clash a b)

theorem apart_append (l : List Item) (i : Item) (h : apart l)
    (hi : ∀ k ∈ l, ¬ clash i k) : apart (l ++ [i]) := by
  unfold apart at *
  rw [List.pairwise_append]
  refine ⟨h, List.pairwise_singleton _ _, ?_⟩
  intro a ha b hb
  simp at hb
  subst hb
  intro hc
  exact hi a ha ((clash_comm a b).1 hc)

/-- **Kept labels never overlap**, whatever the input order. -/
theorem place_apart : ∀ (rest kept : List Item), apart kept → apart (place kept rest)
  | [], kept, h => by simpa [place] using h
  | i :: rest, kept, h => by
    unfold place
    split
    · exact place_apart rest kept h
    · rename_i hany
      apply place_apart rest
      apply apart_append kept i h
      intro k hk hc
      apply hany
      simp only [List.any_eq_true, decide_eq_true_eq]
      exact ⟨k, hk, hc⟩

/-- What was kept stays kept: placement only appends. -/
theorem place_extends : ∀ (rest kept : List Item), ∃ more, place kept rest = kept ++ more
  | [], kept => ⟨[], by simp [place]⟩
  | i :: rest, kept => by
    unfold place
    split
    · exact place_extends rest kept
    · obtain ⟨m, hm⟩ := place_extends rest (kept ++ [i])
      exact ⟨i :: m, by simp [hm]⟩

/-- **Priority is respected**: an item missing from the result clashes
with an item that was kept before it was considered, so a lower-priority
label never displaces a higher-priority one. -/
theorem dropped_has_cause : ∀ (rest kept : List Item) (i : Item),
    i ∈ rest → i ∉ place kept rest →
    ∃ k ∈ place kept rest, clash i k
  | [], _, _, h, _ => by simp at h
  | j :: rest, kept, i, hmem, hnot => by
    unfold place at hnot ⊢
    by_cases hany : kept.any (fun k => decide (clash j k)) = true
    · simp only [hany, ite_true] at hnot ⊢
      rcases List.mem_cons.1 hmem with rfl | hrest
      · -- dropped here: it clashes with a kept item, which stays kept
        simp only [List.any_eq_true, decide_eq_true_eq] at hany
        obtain ⟨k, hk, hc⟩ := hany
        obtain ⟨m, hm⟩ := place_extends rest kept
        exact ⟨k, by rw [hm]; exact List.mem_append_left _ hk, hc⟩
      · exact dropped_has_cause rest kept i hrest hnot
    · simp only [hany] at hnot ⊢
      simp only [Bool.false_eq_true, ite_false] at hnot ⊢
      rcases List.mem_cons.1 hmem with rfl | hrest
      · -- considered here and not clashing: it was kept
        obtain ⟨m, hm⟩ := place_extends rest (kept ++ [i])
        exact absurd (by rw [hm]; simp) hnot
      · exact dropped_has_cause rest (kept ++ [j]) i hrest hnot

/-! ## 3. Spacing between neighbouring line labels -/

/-- `getAnchors`: if `spacing - labelLength < spacing / 4`, the spacing
becomes `labelLength + spacing / 4` (`q` stands for `spacing / 4`). -/
def widened (spacing len q : Int) : Int :=
  if spacing - len < q then len + q else spacing

/-- Neighbouring anchors are `widened` apart and each label reaches
`len / 2` to each side, so the gap between their edges is
`widened - len`, at least a quarter of the spacing. -/
theorem gap_at_least_quarter (spacing len q : Int) : widened spacing len q - len ≥ q := by
  unfold widened
  split <;> omega

/-! ## 4. How long a busy server rests (`radar.rs` `Outage::note_at`) -/

/-- The rest a failure asks for: the server's `Retry-After` capped at
`cap`, else the default (`OUTAGE`). -/
def restFor (ask : Option Nat) (cap dflt : Nat) : Nat :=
  match ask with
  | some a => min a cap
  | none => dflt

/-- The end of the rest after a failure at `now`: the later of the one
running (if any) and `now + rest`. -/
def noteEnd (running : Option Nat) (now rest : Nat) : Nat :=
  match running with
  | some u => max u (now + rest)
  | none => now + rest

/-- A late, shorter answer never ends a rest that is running early. -/
theorem note_never_shortens (u now rest : Nat) : u ≤ noteEnd (some u) now rest :=
  Nat.le_max_left _ _

/-- The server is left alone at least as long as it asked (up to the cap). -/
theorem note_covers_ask (running : Option Nat) (now rest : Nat) :
    now + rest ≤ noteEnd running now rest := by
  cases running with
  | none => exact Nat.le_refl _
  | some u => exact Nat.le_max_right _ _

/-- No answer rests a server longer than the cap past the failure, when
nothing longer was running. -/
theorem rest_le_cap (a cap dflt : Nat) : restFor (some a) cap dflt ≤ cap :=
  Nat.min_le_right _ _
