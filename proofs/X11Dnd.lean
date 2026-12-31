/-!
# X11 drag and drop and the X11 selection bugs

Kernel-checked with core Lean 4 (`lean`, no Mathlib).
* D1 `table_exact`, `table_nodup`, `intern_misses`: answering a Wayland
  request with the atom the X owner itself advertised (an owner table built
  from its TARGETS) is exact and lists each MIME type once; interning the
  MIME name, as upstream Smithay does, can ask for a target the owner never
  offered.
* D2 `resolve_exact`: an atom-name cache filled by pipelined GetAtomName
  requests gives the names one request per atom gives, in at most one round
  trip, and stays correct because the server never renames an atom.
* D3 `fixed_drop_at_pointer`, `upstream_drop_elsewhere`: XdndPosition flow
  control. If the position resent on an action change is the last one sent,
  the target's last position before XdndDrop is the pointer's. Upstream keeps
  the entry position for that resend, and a drop lands there.
* D4: a TARGETS answer that arrives after a Wayland copy is dropped.
* D4R: TARGETS answers out of order; one property per ask (four rotate).
* D5: a drop the X11 target never finishes is retired.
-/
namespace X11Dnd

/-! ## D1: owner table versus interning

MIME types are codes: 0 is `text/plain;charset=utf-8`, 1 is `text/plain`.
`name a` is the code of atom `a`'s name. -/

structure Sp where
  utf8 : Nat
  text : Nat

/-- Atom to MIME type (upstream `mime_from_atom`). -/
def fwd (sp : Sp) (name : Nat → Nat) (a : Nat) : Nat :=
  if a = sp.utf8 then 0 else if a = sp.text then 1 else name a

/-- MIME type to atom (upstream `atom_from_mime`): the two text types map to
fixed atoms, any other is interned by name. -/
def revIntern (sp : Sp) (intern : Nat → Nat) (m : Nat) : Nat :=
  if m = 0 then sp.utf8 else if m = 1 then sp.text else intern m

def addIfNew (f : Nat → Nat) (t : List (Nat × Nat)) (a : Nat) : List (Nat × Nat) :=
  if t.any (fun p => p.1 == f a) then t else t ++ [(f a, a)]

/-- The owner table: per MIME type, the first advertised atom giving it. -/
def table (f : Nat → Nat) (targets : List Nat) : List (Nat × Nat) :=
  targets.foldl (addIfNew f) []

def lookup (t : List (Nat × Nat)) (m : Nat) : Option Nat :=
  (t.find? (fun p => p.1 == m)).map Prod.snd

def Inv (f : Nat → Nat) (done : List Nat) (t : List (Nat × Nat)) : Prop :=
  (∀ p ∈ t, p.2 ∈ done ∧ f p.2 = p.1) ∧ (∀ a ∈ done, ∃ p ∈ t, p.1 = f a)

theorem inv_add (f : Nat → Nat) (done : List Nat) (t : List (Nat × Nat)) (a : Nat)
    (h : Inv f done t) : Inv f (done ++ [a]) (addIfNew f t a) := by
  obtain ⟨h1, h2⟩ := h
  unfold addIfNew
  split
  · rename_i hany
    obtain ⟨q, hq, hqe⟩ := List.any_eq_true.mp hany
    refine ⟨fun p hp => ?_, fun b hb => ?_⟩
    · obtain ⟨x, y⟩ := h1 p hp
      exact ⟨List.mem_append.mpr (Or.inl x), y⟩
    · rcases List.mem_append.mp hb with hb | hb
      · exact h2 b hb
      · simp at hb; subst hb; exact ⟨q, hq, by simpa using hqe⟩
  · refine ⟨fun p hp => ?_, fun b hb => ?_⟩
    · rcases List.mem_append.mp hp with hp | hp
      · obtain ⟨x, y⟩ := h1 p hp
        exact ⟨List.mem_append.mpr (Or.inl x), y⟩
      · simp at hp; subst hp; simp
    · rcases List.mem_append.mp hb with hb | hb
      · obtain ⟨p, hp, e⟩ := h2 b hb
        exact ⟨p, List.mem_append.mpr (Or.inl hp), e⟩
      · simp at hb; subst hb; exact ⟨(f b, b), by simp, rfl⟩

theorem inv_fold (f : Nat → Nat) : ∀ (rest done : List Nat) (t : List (Nat × Nat)),
    Inv f done t → Inv f (done ++ rest) (rest.foldl (addIfNew f) t)
  | [], done, t, h => by simpa using h
  | a :: rest, done, t, h => by
    rw [List.foldl_cons]
    have := inv_fold f rest (done ++ [a]) (addIfNew f t a) (inv_add f done t a h)
    simpa using this

theorem inv_table (f : Nat → Nat) (targets : List Nat) : Inv f targets (table f targets) := by
  have := inv_fold f targets [] [] ⟨by simp, by simp⟩
  simpa [table] using this

/-- D1: each advertised target's MIME type resolves, through the owner
table, to an atom the owner advertised with that same MIME type. -/
theorem table_exact (f : Nat → Nat) (targets : List Nat) (a : Nat) (ha : a ∈ targets) :
    ∃ b, lookup (table f targets) (f a) = some b ∧ b ∈ targets ∧ f b = f a := by
  obtain ⟨h1, h2⟩ := inv_table f targets
  unfold lookup
  cases hq : (table f targets).find? (fun p => p.1 == f a) with
  | none =>
    obtain ⟨p, hp, e⟩ := h2 a ha
    have := List.find?_eq_none.mp hq p hp
    simp [e] at this
  | some q =>
    have hm := List.mem_of_find?_eq_some hq
    have hs := List.find?_some hq
    obtain ⟨x, y⟩ := h1 q hm
    refine ⟨q.2, rfl, x, ?_⟩
    simp at hs; rw [y, hs]

theorem nodup_add (f : Nat → Nat) (t : List (Nat × Nat)) (a : Nat)
    (h : (t.map Prod.fst).Nodup) : ((addIfNew f t a).map Prod.fst).Nodup := by
  unfold addIfNew
  split
  · exact h
  · rename_i hany
    rw [List.map_append, List.nodup_append]
    refine ⟨h, by simp, ?_⟩
    intro x hx y hy e
    simp at hy
    apply hany
    obtain ⟨p, hp, e'⟩ := List.mem_map.mp hx
    exact List.any_eq_true.mpr ⟨p, hp, by simp [e', e, hy]⟩

theorem nodup_fold (f : Nat → Nat) : ∀ (rest : List Nat) (t : List (Nat × Nat)),
    (t.map Prod.fst).Nodup → ((rest.foldl (addIfNew f) t).map Prod.fst).Nodup
  | [], _, h => h
  | a :: rest, t, h => by
    rw [List.foldl_cons]; exact nodup_fold f rest _ (nodup_add f t a h)

/-- D1: the offer lists each MIME type once (upstream lists `text/plain`
twice when the owner advertises both `TEXT` and an atom named `text/plain`). -/
theorem table_nodup (f : Nat → Nat) (targets : List Nat) :
    ((table f targets).map Prod.fst).Nodup :=
  nodup_fold f targets [] (by simp)

/-- D1, the boundary: an owner advertising only an atom named `text/plain`
(atom 5; `TEXT` is atom 2). Interning sends a request for `TEXT`, which the
owner never offered; the owner table asks for atom 5. -/
theorem intern_misses :
    fwd ⟨1, 2⟩ (fun a => if a = 5 then 1 else a + 10) 5 = 1 ∧
    revIntern ⟨1, 2⟩ (fun m => if m = 1 then 5 else m) 1 = 2 ∧
    (2 ∉ [5]) ∧
    lookup (table (fwd ⟨1, 2⟩ (fun a => if a = 5 then 1 else a + 10)) [5]) 1 = some 5 := by
  decide

/-! ## D2: atom-name cache with pipelined misses -/

/-- `server a` is atom `a`'s name; X never renames an atom while the server
lives, so an entry once right stays right. -/
def Consistent (server : Nat → Nat) (cache : List (Nat × Nat)) : Prop :=
  ∀ p ∈ cache, server p.1 = p.2

def misses (cache : List (Nat × Nat)) (as : List Nat) : List Nat :=
  as.filter (fun a => (lookup cache a).isNone)

def fill (server : Nat → Nat) (cache : List (Nat × Nat)) (as : List Nat) : List (Nat × Nat) :=
  cache ++ (misses cache as).map (fun a => (a, server a))

/-- All GetAtomName requests for the misses go out before the first reply is
read: names, the new cache, and the round trips waited for. -/
def resolve (server : Nat → Nat) (cache : List (Nat × Nat)) (as : List Nat) :
    List Nat × List (Nat × Nat) × Nat :=
  let c := fill server cache as
  (as.map (fun a => (lookup c a).getD 0), c, if misses cache as = [] then 0 else 1)

theorem lookup_sound (server : Nat → Nat) (cache : List (Nat × Nat)) (a v : Nat)
    (h : Consistent server cache) (hl : lookup cache a = some v) : server a = v := by
  unfold lookup at hl
  cases hq : cache.find? (fun p => p.1 == a) with
  | none => simp [hq] at hl
  | some q =>
    simp [hq] at hl
    have hm := List.mem_of_find?_eq_some hq
    have hs := List.find?_some hq
    simp at hs
    rw [← hs, ← hl]; exact h q hm

theorem lookup_some_of_mem (cache : List (Nat × Nat)) (a v : Nat) (hm : (a, v) ∈ cache) :
    ∃ w, lookup cache a = some w := by
  unfold lookup
  cases hq : cache.find? (fun p => p.1 == a) with
  | none => have := List.find?_eq_none.mp hq _ hm; simp at this
  | some q => exact ⟨q.2, rfl⟩

theorem lookup_append_some (c d : List (Nat × Nat)) (a w : Nat) (h : lookup c a = some w) :
    lookup (c ++ d) a = some w := by
  unfold lookup at *
  cases hq : c.find? (fun p => p.1 == a) with
  | none => simp [hq] at h
  | some q => simp [List.find?_append, hq] at h ⊢; exact h

theorem fill_consistent (server : Nat → Nat) (cache : List (Nat × Nat)) (as : List Nat)
    (h : Consistent server cache) : Consistent server (fill server cache as) := by
  intro p hp
  rcases List.mem_append.mp hp with hp | hp
  · exact h p hp
  · obtain ⟨a, _, rfl⟩ := List.mem_map.mp hp; rfl

theorem fill_covers (server : Nat → Nat) (cache : List (Nat × Nat)) (as : List Nat)
    (a : Nat) (ha : a ∈ as) : ∃ w, lookup (fill server cache as) a = some w := by
  cases hc : lookup cache a with
  | some w => exact ⟨w, lookup_append_some _ _ _ _ hc⟩
  | none =>
    have hmiss : a ∈ misses cache as := by
      unfold misses; exact List.mem_filter.mpr ⟨ha, by simp [hc]⟩
    exact lookup_some_of_mem _ a (server a)
      (List.mem_append.mpr (Or.inr (List.mem_map.mpr ⟨a, hmiss, rfl⟩)))

/-- D2: the cached, pipelined lookup returns every atom's name, keeps the
cache right, and waits for at most one round trip (none when all hit). -/
theorem resolve_exact (server : Nat → Nat) (cache : List (Nat × Nat)) (as : List Nat)
    (h : Consistent server cache) :
    (resolve server cache as).1 = as.map server ∧
    Consistent server (resolve server cache as).2.1 ∧
    (resolve server cache as).2.2 ≤ 1 ∧
    (misses cache as = [] → (resolve server cache as).2.2 = 0) := by
  have hc := fill_consistent server cache as h
  refine ⟨?_, hc, ?_, ?_⟩
  · simp only [resolve]
    apply List.map_congr_left
    intro a ha
    obtain ⟨w, hw⟩ := fill_covers server cache as a ha
    rw [hw, lookup_sound server _ a w hc hw]; rfl
  · simp only [resolve]; split <;> decide
  · intro hm; simp [resolve, hm]

/-! ## D3: XdndPosition flow control

The source sends one XdndPosition, then waits for XdndStatus; motion in
between is cached and sent on the status. An action change in the status
resends a position. `view` is the last position the target received. -/

inductive Ev where
  | motion (p : Nat)
  | status (changed : Bool)
  | release

structure St where
  pending : Bool
  cached : Option Nat
  last : Nat
  dropped : Bool
  view : Nat
  dropSent : Bool
  pointer : Nat

/-- Send an XdndPosition. Upstream leaves `last` at the entry position. -/
def send (fixed : Bool) (s : St) (q : Nat) : St :=
  { s with view := q, pending := true, last := if fixed then q else s.last }

def step (fixed : Bool) (s : St) : Ev → St
  | .motion p =>
    if s.dropped then s
    else if s.pending then { s with cached := some p, pointer := p }
    else send fixed { s with pointer := p } p
  | .status ch =>
    match s.cached with
    | some q => send fixed { s with pending := false, cached := none } q
    | none =>
      if ch && !s.dropped then send fixed { s with pending := false } s.last
      else if s.dropped then { s with pending := false, dropSent := true }
      else { s with pending := false }
  | .release =>
    if s.dropped then s
    else if s.pending then { s with dropped := true }
    else { s with dropped := true, dropSent := true }

def run (fixed : Bool) (s : St) : List Ev → St
  | [] => s
  | e :: es => run fixed (step fixed s e) es

/-- XdndEnter, then the entry position, awaiting its status. -/
def start (p : Nat) : St :=
  { pending := true, cached := none, last := p, dropped := false, view := p,
    dropSent := false, pointer := p }

def I (s : St) : Prop :=
  s.view = s.last ∧
  (s.cached = none → s.last = s.pointer) ∧
  (∀ q, s.cached = some q → q = s.pointer ∧ s.pending = true) ∧
  (s.dropSent = true → s.dropped = true ∧ s.cached = none)

theorem step_inv (s : St) (e : Ev) (h : I s) : I (step true s e) := by
  obtain ⟨hv, hl, hc, hd⟩ := h
  have hcp : s.pending = false → s.cached = none := by
    intro hp
    cases hcs : s.cached with
    | none => rfl
    | some q => have := (hc q hcs).2; simp [hp] at this
  cases e with
  | motion p =>
    unfold step
    by_cases hdr : s.dropped = true
    · simp only [hdr, ↓reduceIte]; exact ⟨hv, hl, hc, hd⟩
    · by_cases hp : s.pending = true
      · simp only [hdr, hp, ↓reduceIte, Bool.false_eq_true]
        refine ⟨hv, by simp, ?_, ?_⟩
        · intro q hq; simp at hq; exact ⟨hq.symm, rfl⟩
        · intro hs; exact absurd (hd hs).1 hdr
      · have hcn := hcp (by simpa using hp)
        simp only [hdr, hp, ↓reduceIte, Bool.false_eq_true, send]
        refine ⟨rfl, fun _ => rfl, ?_, ?_⟩
        · intro q hq; simp [hcn] at hq
        · intro hs; exact absurd (hd hs).1 hdr
  | status ch =>
    unfold step
    cases hcs : s.cached with
    | some q =>
      simp only [send, ↓reduceIte]
      obtain ⟨hq, _⟩ := hc q hcs
      refine ⟨rfl, fun _ => hq, ?_, ?_⟩
      · intro r hr; simp at hr
      · intro hs; exact absurd (hd hs).2 (by simp [hcs])
    | none =>
      simp only
      by_cases hch : (ch && !s.dropped) = true
      · simp only [hch, ↓reduceIte, send]
        refine ⟨rfl, fun _ => hl hcs, ?_, ?_⟩
        · intro r hr; simp at hr
        · intro hs; exact ⟨(hd hs).1, rfl⟩
      · simp only [hch, Bool.false_eq_true, ↓reduceIte]
        by_cases hdr : s.dropped = true
        · simp only [hdr, ↓reduceIte]
          exact ⟨hv, fun _ => hl hcs, fun q hq => by simp at hq, fun _ => ⟨rfl, rfl⟩⟩
        · simp only [hdr, Bool.false_eq_true, ↓reduceIte]
          exact ⟨hv, fun _ => hl hcs, fun q hq => by simp at hq,
            fun hs => ⟨by simpa [hdr] using (hd hs).1, rfl⟩⟩
  | release =>
    unfold step
    by_cases hdr : s.dropped = true
    · simp only [hdr, ↓reduceIte]; exact ⟨hv, hl, hc, hd⟩
    · by_cases hp : s.pending = true
      · simp only [hdr, hp, ↓reduceIte, Bool.false_eq_true]
        refine ⟨hv, hl, ?_, ?_⟩
        · intro q hq; exact ⟨(hc q hq).1, rfl⟩
        · intro hs; exact absurd (hd hs).1 hdr
      · have hcn := hcp (by simpa using hp)
        simp only [hdr, hp, ↓reduceIte, Bool.false_eq_true]
        exact ⟨hv, hl, fun q hq => by simp [hcn] at hq, fun _ => ⟨rfl, hcn⟩⟩

theorem run_inv (es : List Ev) : ∀ s, I s → I (run true s es) := by
  induction es with
  | nil => intro s h; exact h
  | cons e es ih => intro s h; exact ih _ (step_inv s e h)

/-- D3: with the fix, once XdndDrop is sent the target's last position is
the pointer's last position, for every event sequence. -/
theorem fixed_drop_at_pointer (p : Nat) (es : List Ev)
    (hs : (run true (start p) es).dropSent = true) :
    (run true (start p) es).view = (run true (start p) es).pointer := by
  have h := run_inv es (start p) ⟨rfl, fun _ => rfl, fun q hq => by simp [start] at hq,
    fun hs => by simp [start] at hs⟩
  obtain ⟨hv, hl, _, hd⟩ := h
  rw [hv, hl (hd hs).2]

/-- D3, the boundary: enter at 0, move to 1, the target changes the action,
release. Upstream's resend puts the target back at 0 and the drop lands
there; the fixed source keeps it at 1. -/
theorem upstream_drop_elsewhere :
    let es := [Ev.status false, Ev.motion 1, Ev.status true, Ev.release, Ev.status false]
    (run false (start 0) es).dropSent = true ∧
    (run false (start 0) es).view = 0 ∧ (run false (start 0) es).pointer = 1 ∧
    (run true (start 0) es).view = 1 := by
  decide

/-! ## D4: a late TARGETS answer after a Wayland copy

The X11 WM asks a new X11 owner for TARGETS and, when the answer comes,
makes that X11 selection the Wayland one. A Wayland copy in between makes
the WM the X11 owner; upstream still takes the late answer, so the Wayland
selection becomes an X11 one whose owner has gone (pastes come back empty).
Fixed: the answer is dropped when the X server says the WM owns the
selection. `xs`: the X server's owner (`none`: the WM, holding a Wayland
selection); `shown`: the Wayland selection (`some a`: X11 owner `a`'s,
`none`: a Wayland client's). -/

namespace D4

inductive Ev where
  | xcopy (a : Nat)
  | wl
  | reply (a : Nat)
  deriving DecidableEq

structure St where
  xs : Option Nat
  shown : Option Nat
  deriving DecidableEq

def step (fixed : Bool) (s : St) : Ev → St
  | .xcopy a => { s with xs := some a }
  | .wl => { xs := none, shown := none }
  | .reply a => if fixed && s.xs == none then s else { s with shown := some a }

def run (fixed : Bool) (s : St) : List Ev → St
  | [] => s
  | e :: es => run fixed (step fixed s e) es

def noCopy : List Ev → Bool
  | [] => true
  | .xcopy _ :: _ => false
  | _ :: es => noCopy es

/-- D4, fixed: after a Wayland copy, the Wayland selection stays the
Wayland client's whatever answers arrive, until an X11 client copies. -/
theorem fixed_wayland_sticks (s : St) (es : List Ev) (h : noCopy es = true) :
    (run true (step true s .wl) es) = { xs := none, shown := none } := by
  suffices ∀ es, noCopy es = true → run true { xs := none, shown := none } es =
      { xs := none, shown := none } from this es h
  intro es
  induction es with
  | nil => intro _; rfl
  | cons e es ih =>
    intro h
    cases e with
    | xcopy a => simp [noCopy] at h
    | wl => exact ih (by simpa [noCopy] using h)
    | reply a => exact ih (by simpa [noCopy] using h)

/-- D4, upstream: X11 owner 1 copies, a Wayland client copies, 1's answer
arrives. Upstream shows 1's selection while the WM owns X11's; fixed keeps
the Wayland one. -/
theorem upstream_dead_selection :
    let es := [Ev.xcopy 1, Ev.wl, Ev.reply 1]
    (run false ⟨none, none⟩ es) = ⟨none, some 1⟩ ∧
    (run true ⟨none, none⟩ es) = ⟨none, none⟩ := by
  decide

/-- D4: the owner guard alone does not cover two X11 copies whose answers
arrive out of order. The answer itself does not say which owner sent it,
so with the guard only, both versions end on 1's type list while 2 owns
X11's (a paste still reaches 2, since the bridge converts from the current
X11 owner). `D4R` fixes it. -/
theorem guard_alone_reordered :
    let es := [Ev.xcopy 1, Ev.xcopy 2, Ev.reply 2, Ev.reply 1]
    (run false ⟨none, none⟩ es) = ⟨some 2, some 1⟩ ∧
    (run true ⟨none, none⟩ es) = ⟨some 2, some 1⟩ := by
  decide

end D4

/-! ## D4R: TARGETS answers arriving out of order

Each foreign X11 copy makes the WM ask its owner for TARGETS. Ask `i`
names property `i % 4` (the WM rotates four), and an owner answers into
the property it was asked for: every requestor reads that one. `owners`
lists who each ask went to; `reply i` is the answer to ask `i`. With
`slots`, an answer is taken only if it names the latest ask's property;
both versions keep D4's guard (no answer while the WM owns the selection,
`xs = none`). -/

namespace D4R

inductive Ev where
  | xcopy (a : Nat)
  | wl
  | reply (i : Nat)
  deriving DecidableEq

structure St where
  owners : List Nat
  xs : Option Nat
  shown : Option Nat
  deriving DecidableEq

def step (slots : Bool) (s : St) : Ev → St
  | .xcopy a => { s with owners := s.owners ++ [a], xs := some a }
  | .wl => { s with xs := none, shown := none }
  | .reply i =>
    match s.owners[i]? with
    | none => s
    | some a =>
      if s.xs == none then s
      else if slots && i % 4 != (s.owners.length - 1) % 4 then s
      else { s with shown := some a }

def run (slots : Bool) (s : St) : List Ev → St
  | [] => s
  | e :: es => run slots (step slots s e) es

/-- The latest ask's owner. -/
def latest (s : St) : Option Nat := s.owners[s.owners.length - 1]?

/-- D4R, fixed: an answer to one of the last four asks either changes
nothing or shows the latest ask's owner. -/
theorem slots_show_latest (s : St) (i : Nat)
    (hw : s.owners.length - 1 - i < 4) :
    step true s (.reply i) = s ∨
      (step true s (.reply i)).shown = latest s := by
  simp only [step]
  split
  · exact Or.inl rfl
  · rename_i a h
    split
    · exact Or.inl rfl
    · split
      · exact Or.inl rfl
      · rename_i hk
        right
        have hk' : i % 4 = (s.owners.length - 1) % 4 := by simpa using hk
        rcases List.getElem?_eq_some_iff.mp h with ⟨hi, _⟩
        have he : i = s.owners.length - 1 := by omega
        simp only [latest]
        rw [← he, h]

/-- D4R, fixed: once the latest ask's answer is shown, answers to the last
four asks arriving after it, in any order, leave it shown. -/
theorem slots_settle (s : St) (es : List Nat)
    (hw : ∀ i ∈ es, s.owners.length - 1 - i < 4) (h : s.shown = latest s) :
    (run true s (es.map .reply)).shown = latest s := by
  induction es generalizing s with
  | nil => exact h
  | cons i es ih =>
    have hs : (step true s (.reply i)).owners = s.owners := by
      simp only [step]
      split
      · rfl
      · split
        · rfl
        · split <;> rfl
    have hl : latest (step true s (.reply i)) = latest s := by simp [latest, hs]
    have hw' : ∀ j ∈ es, (step true s (.reply i)).owners.length - 1 - j < 4 := by
      intro j hj; rw [hs]; exact hw j (List.mem_cons_of_mem i hj)
    have hh : (step true s (.reply i)).shown = latest (step true s (.reply i)) := by
      rw [hl]
      rcases slots_show_latest s i (hw i (List.mem_cons_self ..)) with e | e
      · rw [e]; exact h
      · exact e
    show (run true (step true s (.reply i)) (es.map .reply)).shown = latest s
    rw [← hl]; exact ih _ hw' hh

/-- D4R, the failure: owner 1 copies, owner 2 copies, 2's answer comes,
then 1's. Without slots the Wayland side ends on 1's types while 2 owns
the selection; with slots it ends on 2's. -/
theorem guard_only_stale :
    let es := [Ev.xcopy 1, Ev.xcopy 2, Ev.reply 1, Ev.reply 0]
    (run false ⟨[], none, none⟩ es).shown = some 1 ∧
    (run true ⟨[], none, none⟩ es).shown = some 2 := by
  decide

/-- D4R, the boundary: an owner that answers only after four later asks
lands in the latest ask's property, and its stale types are shown. -/
theorem boundary_wrap :
    let es := [Ev.xcopy 1, Ev.xcopy 2, Ev.xcopy 3, Ev.xcopy 4, Ev.xcopy 5,
      Ev.reply 4, Ev.reply 0]
    (run true ⟨[], none, none⟩ es).shown = some 1 := by
  decide

end D4R

/-! ## D5: a drop the X11 target never finishes

A Wayland drag over an X11 window is an offer; after the drop the WM waits
for XdndFinished. While an offer exists, upstream refuses every new X11
drag (it takes `XdndSelection` back). A target that exits or crashes
without XdndFinished leaves the offer forever: X11 drags stay refused and
the Wayland source waits. Fixed: a dropped offer is retired (the source is
cancelled) when its target window is destroyed or a new X11 drag begins;
only an offer still being dragged refuses X11 drags. `offer`: `some d`, an
offer, `d` whether dropped; `waiting`: the Wayland source awaits finished
or cancelled; `xok`: the last X11 drag was let through. -/

namespace D5

inductive Ev where
  | enter
  | drop
  | finished
  | gone
  | xdrag
  deriving DecidableEq

structure St where
  offer : Option Bool
  waiting : Bool
  xok : Bool
  deriving DecidableEq

def step (fixed : Bool) (s : St) : Ev → St
  | .enter => { s with offer := some false }
  | .drop => if s.offer = some false then { s with offer := some true, waiting := true } else s
  | .finished => if s.offer = some true then { s with offer := none, waiting := false } else s
  | .gone => if fixed && s.offer = some true then { s with offer := none, waiting := false } else s
  | .xdrag =>
    match s.offer with
    | none => { s with xok := true }
    | some false => { s with xok := false }
    | some true => if fixed then { offer := none, waiting := false, xok := true } else { s with xok := false }

def run (fixed : Bool) (s : St) : List Ev → St
  | [] => s
  | e :: es => run fixed (step fixed s e) es

/-- D5, fixed: an X11 drag is refused exactly while a Wayland drag over an
X11 window is still in progress. -/
theorem fixed_refuses_only_mid_drag (s : St) :
    (step true s .xdrag).xok = false ↔ s.offer = some false := by
  rcases s with ⟨o, w, x⟩
  rcases o with _ | _ | _ <;> simp [step]

/-- D5, upstream: an X11 drag is refused whenever any offer exists,
finished or not. -/
theorem upstream_refuses_any_offer (s : St) :
    (step false s .xdrag).xok = false ↔ s.offer.isSome = true := by
  rcases s with ⟨o, w, x⟩
  rcases o with _ | _ | _ <;> simp [step]

/-- D5, fixed: when the target of a dropped offer is destroyed, the offer
is gone and the Wayland source is answered. -/
theorem fixed_gone_releases (s : St) (h : s.offer = some true) :
    step true s .gone = { s with offer := none, waiting := false } := by
  simp [step, h]

/-- D5, the observed failure: a drop, the target exits without
XdndFinished, then two X11 drags. Upstream refuses both and the source
waits on; fixed lets them through and the source has been answered. -/
theorem upstream_stuck :
    let es := [Ev.enter, Ev.drop, Ev.gone, Ev.xdrag, Ev.xdrag]
    run false ⟨none, false, true⟩ es = ⟨some true, true, false⟩ ∧
    run true ⟨none, false, true⟩ es = ⟨none, false, true⟩ := by
  decide

end D5

end X11Dnd

#print axioms X11Dnd.table_exact
#print axioms X11Dnd.table_nodup
#print axioms X11Dnd.intern_misses
#print axioms X11Dnd.resolve_exact
#print axioms X11Dnd.fixed_drop_at_pointer
#print axioms X11Dnd.upstream_drop_elsewhere
#print axioms X11Dnd.D4.fixed_wayland_sticks
#print axioms X11Dnd.D4.upstream_dead_selection
#print axioms X11Dnd.D4.guard_alone_reordered
#print axioms X11Dnd.D4R.slots_show_latest
#print axioms X11Dnd.D4R.slots_settle
#print axioms X11Dnd.D4R.guard_only_stale
#print axioms X11Dnd.D4R.boundary_wrap
#print axioms X11Dnd.D5.fixed_refuses_only_mid_drag
#print axioms X11Dnd.D5.upstream_refuses_any_offer
#print axioms X11Dnd.D5.fixed_gone_releases
#print axioms X11Dnd.D5.upstream_stuck
