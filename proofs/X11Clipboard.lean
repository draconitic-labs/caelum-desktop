/-
  Gap "Copies from X11 apps don't reach the clipboard history":
  design proofs.

  Core Lean 4 only (no Mathlib). Check with
    lean proofs/X11Clipboard.lean

  X1  The X11 WM's translated mime list cannot tell whether a password
      manager marked the selection secret: an own TARGETS read is needed.
  X2  A bounded GetProperty of k > c bytes decides the history's cap `c`
      exactly as reading the whole property would, and moves at most k bytes.
  X3  The same for INCR: chunked reads, each bounded by k > c, abort at the
      first prefix over the cap, give the full read's answer, and move at
      most c + k bytes; an INCR size header over the cap decides alone.
  X4  An answer from the reader thread is accepted only while no selection
      change happened since the request that issued its generation, and the
      answer for the newest X11 selection is accepted.
-/

namespace X11Clipboard

/-! ## X1. The translated target list forgets the secret hint

Smithay 0.7 (`xwayland/xwm/mod.rs`, the TARGETS arm of `SelectionNotify`)
maps each target atom to `Option mime`: `UTF8_STRING` and `TEXT` to the two
text mime types, `TARGETS`/`TIMESTAMP` to nothing, any other atom to its
name if the name contains '/', else to nothing. `x-kde-passwordManagerHint`
has no '/', so it maps to nothing. `XwmHandler::new_selection` receives
`targets.filterMap tr`. -/

section X1
variable {A M : Type}

/-- Smithay's per-atom rule, over abstract atoms: `utf8`/`text` are the two
    special text atoms, `isMeta` says TARGETS/TIMESTAMP, `slash` says the
    name contains '/', `name` is the atom's name as a mime type. -/
def smithayTr [DecidableEq A] (utf8 text : A) (utf8Mime textMime : M)
    (isMeta slash : A → Bool) (name : A → M) (a : A) : Option M :=
  if a = utf8 then some utf8Mime
  else if a = text then some textMime
  else if isMeta a then none
  else if slash a then some (name a)
  else none

/-- The hint (no '/', not a special atom) translates to nothing. -/
theorem smithay_drops_hint [DecidableEq A] (utf8 text hint : A) (utf8Mime textMime : M)
    (isMeta slash : A → Bool) (name : A → M)
    (h1 : hint ≠ utf8) (h2 : hint ≠ text) (hs : slash hint = false) :
    smithayTr utf8 text utf8Mime textMime isMeta slash name hint = none := by
  unfold smithayTr
  simp [h1, h2, hs]

/-- Any translation that drops the hint maps a list with the hint and the
    same list without it to the same mime list. -/
theorem translation_forgets (tr : A → Option M) (u hint : A) (h : tr hint = none) :
    [u, hint].filterMap tr = [u].filterMap tr := by
  cases hu : tr u <;> simp [List.filterMap, hu, h]

/-- So no function of the translated list decides "the owner offers the
    hint": the secret bit must come from the raw TARGETS. -/
theorem no_decider_from_translation [DecidableEq A] (tr : A → Option M) (u hint : A)
    (h : tr hint = none) (hne : u ≠ hint) :
    ¬ ∃ f : List M → Bool, ∀ ts : List A, f (ts.filterMap tr) = ts.contains hint := by
  intro ⟨f, hf⟩
  have e1 := hf [u, hint]
  have e2 := hf [u]
  rw [translation_forgets tr u hint h] at e1
  rw [e1] at e2
  have h1 : ([u, hint].contains hint) = true := by simp
  have h2 : ([u].contains hint) = false := by
    rw [List.contains_cons, List.contains_nil, Bool.or_false]
    exact beq_false_of_ne (fun e => hne e.symm)
  rw [h1, h2] at e2
  exact Bool.noConfusion e2

/-- The raw list decides it trivially (what the reader thread does). -/
theorem raw_decides [DecidableEq A] (hint : A) :
    ∃ f : List A → Bool, ∀ ts : List A, f ts = ts.contains hint :=
  ⟨fun ts => ts.contains hint, fun _ => rfl⟩

end X1

/-! ## X2. A bounded read decides the cap

The history keeps text up to `c = MAX_TEXT` bytes and drops longer text.
`fullRead` is the policy over the whole property; `boundedRead c k` reads
only the first `k` bytes (GetProperty `long_length = ⌊c/4⌋ + 1` words, so
`k = 4·(⌊c/4⌋ + 1) > c`). -/

section X2
variable {α : Type}

def fullRead (c : Nat) (d : List α) : Option (List α) :=
  if d.length ≤ c then some d else none

def boundedRead (c k : Nat) (d : List α) : Option (List α) :=
  if (d.take k).length ≤ c then some (d.take k) else none

theorem bounded_eq_full (c k : Nat) (hk : c < k) (d : List α) :
    boundedRead c k d = fullRead c d := by
  unfold boundedRead fullRead
  by_cases h : d.length ≤ c
  · have ht : d.take k = d := List.take_of_length_le (by omega)
    simp [ht, h]
  · have hl : (d.take k).length = min k d.length := List.length_take
    have : ¬ (d.take k).length ≤ c := by
      rw [hl]; omega
    simp only [h, this, ↓reduceIte]

/-- The bytes that cross the connection. -/
theorem bounded_moves_at_most (k : Nat) (d : List α) : (d.take k).length ≤ k := by
  rw [List.length_take]; omega

/-- The word size: `4·(c/4 + 1)` bytes exceed `c`. -/
theorem words_exceed (c : Nat) : c < 4 * (c / 4 + 1) := by omega

end X2

/-! ## X3. INCR transfers

The owner sends chunks `cs`; the text is their concatenation. Each chunk
is read with a GetProperty bounded by `k` bytes; the reader aborts at the
first chunk that takes the accumulated text over `c`. -/

section X3
variable {α : Type}

def incr (c k : Nat) : List α → List (List α) → Option (List α)
  | acc, [] => some acc
  | acc, ch :: cs =>
    if (acc ++ ch.take k).length ≤ c then incr c k (acc ++ ch.take k) cs else none

theorem incr_eq_full (c k : Nat) (hk : c < k) :
    ∀ (cs : List (List α)) (acc : List α), acc.length ≤ c →
      incr c k acc cs = fullRead c (acc ++ cs.flatten) := by
  intro cs
  induction cs with
  | nil =>
    intro acc h
    simp [incr, fullRead, h]
  | cons ch cs ih =>
    intro acc h
    simp only [incr]
    by_cases hle : (acc ++ ch.take k).length ≤ c
    · have hlt : ch.length ≤ k := by
        have e : (ch.take k).length = min k ch.length := List.length_take
        have : (ch.take k).length ≤ c := by
          rw [List.length_append] at hle; omega
        omega
      have ht : ch.take k = ch := List.take_of_length_le hlt
      simp only [hle, ↓reduceIte]
      rw [ih _ hle, ht, List.flatten_cons, List.append_assoc]
    · simp only [hle, ↓reduceIte]
      unfold fullRead
      have e : (ch.take k).length = min k ch.length := List.length_take
      have big : c < (acc ++ (ch :: cs).flatten).length := by
        rw [List.flatten_cons, List.length_append, List.length_append]
        rw [List.length_append] at hle
        omega
      have : ¬ (acc ++ (ch :: cs).flatten).length ≤ c := by omega
      simp only [this, ↓reduceIte]

/-- The INCR header carries a lower bound on the size; over the cap it
    decides without moving any text. -/
theorem incr_header_abort (c L : Nat) (d : List α) (hL : L ≤ d.length) (h : c < L) :
    fullRead c d = none := by
  unfold fullRead
  have : ¬ d.length ≤ c := by omega
  simp [this]

/-- Bytes moved by the chunked read, starting from `a` accumulated bytes. -/
def moved (c k : Nat) : Nat → List (List α) → Nat
  | _, [] => 0
  | a, ch :: cs =>
    if a + (ch.take k).length ≤ c then (ch.take k).length + moved c k (a + (ch.take k).length) cs
    else (ch.take k).length

/-- At most `c + k` bytes cross the connection, however long the text. -/
theorem moved_bound (c k : Nat) :
    ∀ (cs : List (List α)) (a : Nat), a ≤ c → a + moved c k a cs ≤ c + k := by
  intro cs
  induction cs with
  | nil => intro a h; simp [moved]; omega
  | cons ch cs ih =>
    intro a h
    simp only [moved]
    have hk : (ch.take k).length ≤ k := by rw [List.length_take]; omega
    by_cases hle : a + (ch.take k).length ≤ c
    · simp only [hle, ↓reduceIte]
      have := ih (a + (ch.take k).length) hle
      omega
    · simp only [hle, ↓reduceIte]; omega

end X3

/-! ## X4. Generations: stale answers are dropped, the newest is accepted

The compositor keeps a counter `gen` and the generation it awaits. An X11
clipboard selection issues `gen + 1` and awaits it; any other selection
change (a Wayland client's, `SetClipboard`, the X11 owner clearing it)
awaits nothing; an answer is accepted iff it carries the awaited
generation, which it consumes. -/

section X4

inductive Ev where
  | x11
  | other
  | answer (g : Nat)

structure St where
  gen : Nat
  awaiting : Option Nat

/-- One event: the new state and whether an answer was accepted. -/
def step (s : St) : Ev → St × Bool
  | .x11 => (⟨s.gen + 1, some (s.gen + 1)⟩, false)
  | .other => (⟨s.gen, none⟩, false)
  | .answer g => if s.awaiting = some g then (⟨s.gen, none⟩, true) else (s, false)

def run (s : St) : List Ev → St
  | [] => s
  | e :: es => run (step s e).1 es

def isAnswer : Ev → Bool
  | .answer _ => true
  | _ => false

/-- After the selection that issued `g` was superseded: every awaited
    generation is newer than `g`. -/
def Superseded (g : Nat) (s : St) : Prop :=
  g ≤ s.gen ∧ ∀ h, s.awaiting = some h → g < h

theorem superseded_step (g : Nat) (s : St) (e : Ev) (hs : Superseded g s) :
    Superseded g (step s e).1 := by
  obtain ⟨hg, ha⟩ := hs
  cases e with
  | x11 =>
    refine ⟨by simp [step]; omega, ?_⟩
    intro h hh
    simp [step] at hh
    omega
  | other =>
    exact ⟨by simp [step]; omega, by intro h hh; simp [step] at hh⟩
  | answer g' =>
    by_cases hw : s.awaiting = some g'
    · exact ⟨by simp [step, hw]; omega, by intro h hh; simp [step, hw] at hh⟩
    · simp only [step, hw, ↓reduceIte]
      exact ⟨hg, ha⟩

theorem superseded_run (g : Nat) :
    ∀ (es : List Ev) (s : St), Superseded g s → Superseded g (run s es) := by
  intro es
  induction es with
  | nil => intro s h; exact h
  | cons e es ih => intro s h; exact ih _ (superseded_step g s e h)

/-- Answers do not change the counter. -/
theorem answers_keep_gen :
    ∀ (as : List Ev) (s : St), as.all isAnswer = true → (run s as).gen = s.gen := by
  intro as
  induction as with
  | nil => intro s _; rfl
  | cons e as ih =>
    intro s h
    simp only [List.all_cons, Bool.and_eq_true] at h
    cases e with
    | answer g' =>
      simp only [run]
      rw [ih _ h.2]
      by_cases hw : s.awaiting = some g'
      · simp [step, hw]
      · simp [step, hw]
    | x11 => simp [isAnswer] at h
    | other => simp [isAnswer] at h

/-- A stale answer is dropped: an X11 selection issues `g`; any answers
    may follow; then any selection change; then anything. The answer for
    `g` is not accepted afterwards. -/
theorem stale_dropped (s : St) (as es : List Ev) (e : Ev)
    (has : as.all isAnswer = true) (he : isAnswer e = false) :
    let s1 := (step s .x11).1
    let g := s1.gen
    (step (run (step (run s1 as) e).1 es) (.answer g)).2 = false := by
  intro s1 g
  have hgen : (run s1 as).gen = g := answers_keep_gen as s1 has
  have hsup : Superseded g (step (run s1 as) e).1 := by
    cases e with
    | answer _ => simp [isAnswer] at he
    | x11 =>
      refine ⟨by simp [step]; omega, ?_⟩
      intro h hh; simp [step] at hh; omega
    | other =>
      exact ⟨by simp [step]; omega, by intro h hh; simp [step] at hh⟩
  obtain ⟨_, ha⟩ := superseded_run g es _ hsup
  generalize hr : run (step (run s1 as) e).1 es = r at ha
  by_cases hw : r.awaiting = some g
  · have := ha g hw; omega
  · simp [step, hw]

/-- The newest X11 selection's answer is accepted: after it is issued,
    answers for other generations leave it awaited. -/
theorem fresh_accepted (s : St) (gs : List Nat) :
    let s1 := (step s .x11).1
    let g := s1.gen
    (∀ h ∈ gs, h ≠ g) →
    (step (run s1 (gs.map Ev.answer)) (.answer g)).2 = true := by
  intro s1 g hgs
  have key : ∀ (gs : List Nat) (t : St), t.awaiting = some g → (∀ h ∈ gs, h ≠ g) →
      (run t (gs.map Ev.answer)).awaiting = some g := by
    intro gs
    induction gs with
    | nil => intro t ht _; simpa [run] using ht
    | cons h gs ih =>
      intro t ht hne
      simp only [List.map_cons, run]
      have hh : h ≠ g := hne h (by simp)
      have : t.awaiting ≠ some h := by rw [ht]; intro e; injection e with e; exact hh e.symm
      simp only [step, this, ↓reduceIte]
      exact ih t ht (fun x hx => hne x (by simp [hx]))
  have h1 : s1.awaiting = some g := rfl
  have := key gs s1 h1 hgs
  simp [step, this]

end X4

end X11Clipboard
