/-!
# Runtime global shortcuts

Lean 4.36.0, core only (no Mathlib). Check with
`lean proofs/RuntimeShortcuts.lean` (exit 0, no
`sorry`; `#print axioms` at the end lists what each result rests on).

Four results, each tied to a program expression and the design choice it
supports:

* R1 (`crates/caelum-kglobalaccel/src/registry.rs`, `Registry::key`,
  `drop_held`, `lost_compositor`, `invoke`): every `globalShortcutPressed`
  the service emits for a shortcut is followed by exactly one
  `globalShortcutReleased` before the next press, whatever order presses,
  releases, unregistrations, compositor restarts and `invokeShortcut`
  calls arrive in. This is what push-to-talk relies on. kglobalacceld
  6.8.4 breaks it on two paths (`invokeShortcut`, used by the lock screen,
  emits only Pressed; a release consumed elsewhere is only noticed at the
  next press of the key), shown by `plasma_invoke_unpaired`.
* R2 (`crates/caelum-kglobalaccel/src/caelum_table.rs`, `keys_of`,
  `set_keys`): Caelum's own `[[shortcut]]` table, seen through the
  kglobalaccel interface as per-component actions (by each entry's
  `kde` provenance), is a lens. Setting one action's keys and reading
  them back gives what was set (`put_get`), leaves every other action's
  keys alone (`independent`), and setting what was read changes nothing
  observable (`get_put`). The edit is done in place, so the compositor's
  first-entry-wins lookup changes only for the keys the user touched
  (`first_unchanged`), and when no other entry binds a key the compositor
  runs exactly the action the interface shows for it (`shown_is_run`).
* R3 (`caelum-comp/src/wm/global_keys.rs` and the service's grab table):
  checking Caelum's table first and then the service's grabs (each key's
  lowest-serial runtime shortcut) is the single-registry rule of Plasma,
  where KWin's own actions are older (lower serials) than any app's
  (`two_stage_is_registry`).
* R4 (`registry.rs`, `mark_caelum`; `caelum-config/src/plasma.rs`,
  `shortcuts`): a desktop file's shortcut is Caelum's only while the table
  has an entry imported from it, and kglobalacceld's otherwise; importing
  it and not importing it give the same keys (`import_agrees`), and a
  press runs the same action (`same_action`). Old tables, new tables and
  applications installed after the import all behave as in Plasma.
-/

namespace RuntimeShortcuts

/-! ## R1. Pressed and Released pair up per shortcut

Model of the service's emission state (`Registry::active` and `held` in
the program). A shortcut id is active while registered, present and not
blocked; it is held between an emitted Pressed and its Released. Events:

* `press i`, `repeat i`, `release i`: the compositor reports grab `i`'s
  key going down, auto-repeating, coming up;
* `activate i`: registered and present (`setShortcutKeys` with SetPresent);
* `drop i`: unregistered, `setInactive`, keys changed, blocked;
* `lost`: the compositor connection closed (compositor restart);
* `invoke i`: the D-Bus method `invokeShortcut`. -/

inductive Ev where
  | press (i : Nat)
  | rep (i : Nat)
  | release (i : Nat)
  | activate (i : Nat)
  | drop (i : Nat)
  | lost
  | invoke (i : Nat)

inductive Sig where
  | pressed (i : Nat)
  | repeated (i : Nat)
  | released (i : Nat)

structure St where
  active : List Nat
  held : List Nat

def unheld (i : Nat) (l : List Nat) : List Nat := l.filter (fun j => j != i)

/-- The program's transition: what the service emits for each event. -/
def step (s : St) : Ev → St × List Sig
  | .press i =>
    if i ∈ s.active ∧ i ∉ s.held then ({ s with held := i :: s.held }, [.pressed i]) else (s, [])
  | .rep i => if i ∈ s.held then (s, [.repeated i]) else (s, [])
  | .release i =>
    if i ∈ s.held then ({ s with held := unheld i s.held }, [.released i]) else (s, [])
  | .activate i => ({ s with active := i :: s.active }, [])
  | .drop i =>
    let s' : St := { active := unheld i s.active, held := unheld i s.held }
    if i ∈ s.held then (s', [.released i]) else (s', [])
  | .lost => ({ s with held := [] }, s.held.map .released)
  | .invoke i =>
    if i ∈ s.active ∧ i ∉ s.held then (s, [.pressed i, .released i]) else (s, [])

/-- Pressed signals for `x`. -/
def pc (x : Nat) : List Sig → Nat
  | [] => 0
  | .pressed y :: t => (if y = x then 1 else 0) + pc x t
  | _ :: t => pc x t

/-- Released signals for `x`. -/
def rc (x : Nat) : List Sig → Nat
  | [] => 0
  | .released y :: t => (if y = x then 1 else 0) + rc x t
  | _ :: t => rc x t

theorem pc_append (x : Nat) (a b : List Sig) : pc x (a ++ b) = pc x a + pc x b := by
  induction a with
  | nil => simp [pc]
  | cons h t ih => cases h <;> simp [pc, ih] <;> omega

theorem rc_append (x : Nat) (a b : List Sig) : rc x (a ++ b) = rc x a + rc x b := by
  induction a with
  | nil => simp [rc]
  | cons h t ih => cases h <;> simp [rc, ih] <;> omega

theorem pc_released (x : Nat) (l : List Nat) : pc x (l.map .released) = 0 := by
  induction l with
  | nil => rfl
  | cons h t ih => simp [pc, ih]

theorem rc_released (x : Nat) (l : List Nat) (hl : l.Nodup) :
    rc x (l.map .released) = if x ∈ l then 1 else 0 := by
  induction l with
  | nil => simp [rc]
  | cons h t ih =>
    rw [List.nodup_cons] at hl
    simp only [List.map_cons, rc, ih hl.2, List.mem_cons]
    by_cases hx : h = x
    · subst hx; simp [hl.1]
    · have : ¬ x = h := fun e => hx e.symm
      simp [hx, this]

theorem mem_unheld (i j : Nat) (l : List Nat) : j ∈ unheld i l ↔ j ∈ l ∧ j ≠ i := by
  simp [unheld, List.mem_filter]

theorem nodup_unheld (i : Nat) (l : List Nat) (h : l.Nodup) : (unheld i l).Nodup :=
  List.Pairwise.filter _ h

/-- The invariant: held ids are distinct and active, and for every id the
Pressed signals so far exceed the Released ones by one exactly while it
is held. -/
def Inv (s : St) (out : List Sig) : Prop :=
  s.held.Nodup ∧ (∀ x, x ∈ s.held → x ∈ s.active) ∧
    ∀ x, pc x out = rc x out + (if x ∈ s.held then 1 else 0)

theorem inv_step (s : St) (out : List Sig) (e : Ev) (h : Inv s out) :
    Inv (step s e).1 (out ++ (step s e).2) := by
  obtain ⟨hnd, hact, hbal⟩ := h
  cases e with
  | press i =>
    simp only [step]
    split
    · rename_i hc
      refine ⟨List.nodup_cons.mpr ⟨hc.2, hnd⟩, ?_, ?_⟩
      · intro x hx
        rcases List.mem_cons.mp hx with rfl | hx
        · exact hc.1
        · exact hact x hx
      · intro x
        have := hbal x
        simp only [pc_append, rc_append, pc, rc, List.mem_cons]
        by_cases hx : i = x
        · subst hx; simp [hc.2] at this ⊢; omega
        · have hx' : ¬ x = i := fun e => hx e.symm
          simp [hx, hx'] at this ⊢; omega
    · exact ⟨hnd, hact, by intro x; simpa using hbal x⟩
  | rep i =>
    simp only [step]
    split
    · refine ⟨hnd, hact, ?_⟩
      intro x; have := hbal x; simp [pc_append, rc_append, pc, rc] at this ⊢; omega
    · exact ⟨hnd, hact, by intro x; simpa using hbal x⟩
  | release i =>
    simp only [step]
    split
    · rename_i hi
      refine ⟨nodup_unheld i _ hnd, ?_, ?_⟩
      · intro x hx; exact hact x ((mem_unheld i x _).mp hx).1
      · intro x
        have := hbal x
        simp only [pc_append, rc_append, pc, rc, mem_unheld]
        by_cases hx : i = x
        · subst hx; simp [hi] at this ⊢; omega
        · have hx' : ¬ x = i := fun e => hx e.symm
          simp [hx, hx'] at this ⊢; omega
    · exact ⟨hnd, hact, by intro x; simpa using hbal x⟩
  | activate i =>
    refine ⟨hnd, ?_, ?_⟩
    · intro x hx; exact List.mem_cons_of_mem _ (hact x hx)
    · intro x; simp only [step, List.append_nil]; exact hbal x
  | drop i =>
    simp only [step]
    have hnd' := nodup_unheld i _ hnd
    have hact' : ∀ x, x ∈ unheld i s.held → x ∈ unheld i s.active := by
      intro x hx
      have := (mem_unheld i x _).mp hx
      exact (mem_unheld i x _).mpr ⟨hact x this.1, this.2⟩
    split
    · rename_i hi
      refine ⟨hnd', hact', ?_⟩
      intro x
      have := hbal x
      simp only [pc_append, rc_append, pc, rc, mem_unheld]
      by_cases hx : i = x
      · subst hx; simp [hi] at this ⊢; omega
      · have hx' : ¬ x = i := fun e => hx e.symm
        simp [hx, hx'] at this ⊢; omega
    · rename_i hi
      refine ⟨hnd', hact', ?_⟩
      intro x
      have := hbal x
      simp only [List.append_nil, mem_unheld]
      by_cases hx : i = x
      · subst hx; simp [hi] at this ⊢; omega
      · have hx' : ¬ x = i := fun e => hx e.symm
        simp [hx'] at this ⊢; omega
  | lost =>
    refine ⟨List.nodup_nil, by simp [step], ?_⟩
    intro x
    have := hbal x
    simp only [step, pc_append, rc_append, pc_released, rc_released x _ hnd]
    simp at this ⊢; omega
  | invoke i =>
    simp only [step]
    split
    · refine ⟨hnd, hact, ?_⟩
      intro x
      have := hbal x
      simp only [pc_append, rc_append, pc, rc]
      by_cases hx : i = x
      · subst hx; simp at this ⊢; omega
      · simp [hx] at this ⊢; omega
    · exact ⟨hnd, hact, by intro x; simpa using hbal x⟩

/-- Runs a trace, collecting what was emitted. -/
def run : St → List Sig → List Ev → St × List Sig
  | s, out, [] => (s, out)
  | s, out, e :: es => run (step s e).1 (out ++ (step s e).2) es

theorem inv_run (s : St) (out : List Sig) (es : List Ev) (h : Inv s out) :
    Inv (run s out es).1 (run s out es).2 := by
  induction es generalizing s out with
  | nil => exact h
  | cons e es ih => exact ih _ _ (inv_step s out e h)

def start : St := { active := [], held := [] }

/-- **R1.** From the start, after any events, every shortcut has had as many
Released as Pressed signals, plus one exactly while its key is held; so a
Released never comes without a Pressed before it, and no shortcut is left
pressed once its key is up, it is unregistered, or the compositor goes. -/
theorem paired (es : List Ev) (x : Nat) :
    pc x (run start [] es).2 = rc x (run start [] es).2 +
      (if x ∈ (run start [] es).1.held then 1 else 0) :=
  (inv_run start [] es ⟨List.nodup_nil, by simp [start], by intro x; simp [start, pc, rc]⟩).2.2 x

theorem released_never_leads (es : List Ev) (x : Nat) :
    rc x (run start [] es).2 ≤ pc x (run start [] es).2 := by
  have := paired es x; split at this <;> omega

/-- After the compositor connection is lost nothing is held, so every
Pressed so far has its Released. -/
theorem lost_releases_all (es : List Ev) (x : Nat) :
    pc x (run start [] (es ++ [.lost])).2 = rc x (run start [] (es ++ [.lost])).2 := by
  have h := paired (es ++ [.lost]) x
  have : (run start [] (es ++ [.lost])).1.held = [] := by
    have hsplit : ∀ (s : St) (out : List Sig) (a b : List Ev),
        run s out (a ++ b) = run (run s out a).1 (run s out a).2 b := by
      intro s out a b
      induction a generalizing s out with
      | nil => rfl
      | cons e es ih => exact ih _ _
    rw [hsplit]; rfl
  rw [this] at h; simpa using h

/-- kglobalacceld 6.8.4's `Component::invokeShortcut` emits only Pressed
(the lock screen invokes allowed shortcuts this way), so after one call
the counts differ for good: the program emits Pressed then Released. -/
def plasmaInvoke (i : Nat) : List Sig := [.pressed i]

theorem plasma_invoke_unpaired (i : Nat) :
    pc i (plasmaInvoke i) = rc i (plasmaInvoke i) + 1 := by
  simp [plasmaInvoke, pc, rc]

/-! ## R2. Caelum's table through the kglobalaccel interface is a lens

Model of `caelum_table.rs`. An entry is a `[[shortcut]]`: keys, an action,
and the Plasma action it was imported from (`kde = "kwin/Window Close"`,
`None` for entries the user wrote). `map p` is the importer's mapping of
Plasma action `p` to a Caelum action (`caelum_config::plasma::caelum_action`).
Entry `e` belongs to `p` when it came from `p` and still runs `p`'s
action; an entry whose action the user changed falls out of `p` (it shows
under the `caelum` component instead). -/

section Lens

set_option linter.unusedSectionVars false

variable {P A K : Type} [DecidableEq P] [DecidableEq A] [DecidableEq K]

structure Entry (P A K : Type) where
  keys : List K
  act : A
  prov : Option P

def owns (map : P → Option A) (p : P) (e : Entry P A K) : Bool :=
  decide (e.prov = some p) && decide (map p = some e.act)

/-- The keys the interface shows for `p` (`keys_of`). -/
def keysOf (map : P → Option A) (p : P) : List (Entry P A K) → List K
  | [] => []
  | e :: t => (if owns map p e then e.keys else []) ++ keysOf map p t

/-- Setting `p`'s keys (`set_keys`): the first entry of `p` is replaced in
place, later ones are dropped; with none, the entry is appended. -/
def setKeys (map : P → Option A) (p : P) (a : A) (ks : List K) :
    List (Entry P A K) → List (Entry P A K)
  | [] => [⟨ks, a, some p⟩]
  | e :: t =>
    if owns map p e then ⟨ks, a, some p⟩ :: t.filter (fun e => !owns map p e)
    else e :: setKeys map p a ks t

theorem keysOf_filter_self (map : P → Option A) (p : P) (t : List (Entry P A K)) :
    keysOf map p (t.filter (fun e => !owns map p e)) = [] := by
  induction t with
  | nil => rfl
  | cons e t ih =>
    by_cases h : owns map p e
    · simp [List.filter, h, ih]
    · simp [List.filter, h, keysOf, ih]

theorem owns_other (map : P → Option A) {p q : P} (hpq : q ≠ p) (e : Entry P A K)
    (h : owns map p e = true) : owns map q e = false := by
  simp [owns] at h ⊢
  intro hq; exact absurd (Option.some.inj (h.1.symm.trans hq)) (Ne.symm hpq)

theorem keysOf_filter_other (map : P → Option A) {p q : P} (hpq : q ≠ p)
    (t : List (Entry P A K)) :
    keysOf map q (t.filter (fun e => !owns map p e)) = keysOf map q t := by
  induction t with
  | nil => rfl
  | cons e t ih =>
    by_cases h : owns map p e
    · simp [List.filter, h, keysOf, owns_other map hpq e h, ih]
    · simp [List.filter, h, keysOf, ih]

/-- **PutGet**: what is set is what the interface then shows. -/
theorem put_get (map : P → Option A) (p : P) (a : A) (hp : map p = some a) (ks : List K)
    (t : List (Entry P A K)) : keysOf map p (setKeys map p a ks t) = ks := by
  have hn : owns map p (⟨ks, a, some p⟩ : Entry P A K) = true := by simp [owns, hp]
  induction t with
  | nil => simp [setKeys, keysOf, hn]
  | cons e t ih =>
    by_cases h : owns map p e
    · simp [setKeys, h, keysOf, hn, keysOf_filter_self]
    · simp [setKeys, h, keysOf, ih]

/-- Setting `p` leaves every other action's keys as they were. -/
theorem independent (map : P → Option A) (p q : P) (hpq : q ≠ p) (a : A) (ks : List K)
    (t : List (Entry P A K)) : keysOf map q (setKeys map p a ks t) = keysOf map q t := by
  have hn : owns map q (⟨ks, a, some p⟩ : Entry P A K) = false := by
    simp [owns]; intro h; exact absurd h.symm hpq
  induction t with
  | nil => simp [setKeys, keysOf, hn]
  | cons e t ih =>
    by_cases h : owns map p e
    · simp [setKeys, h, keysOf, hn, owns_other map hpq e h, keysOf_filter_other map hpq]
    · simp [setKeys, h, keysOf, ih]

/-- **GetPut**: writing back what was read changes nothing the interface
shows, for any action. -/
theorem get_put (map : P → Option A) (p : P) (a : A) (hp : map p = some a)
    (t : List (Entry P A K)) (q : P) :
    keysOf map q (setKeys map p a (keysOf map p t) t) = keysOf map q t := by
  by_cases hq : q = p
  · subst hq; exact put_get map q a hp _ t
  · exact independent map p q hq a _ t

/-- The compositor's lookup (`Table::build` keeps the first entry for a key). -/
def first (k : K) : List (Entry P A K) → Option A
  | [] => none
  | e :: t => if k ∈ e.keys then some e.act else first k t

theorem keysOf_cons_owned (map : P → Option A) (p : P) (e : Entry P A K)
    (t : List (Entry P A K)) (h : owns map p e = true) (k : K)
    (hk : k ∉ keysOf map p (e :: t)) : k ∉ e.keys ∧ k ∉ keysOf map p t := by
  simp [keysOf, h] at hk; exact hk

theorem first_filter (map : P → Option A) (p : P) (k : K) (t : List (Entry P A K))
    (hk : k ∉ keysOf map p t) : first k (t.filter (fun e => !owns map p e)) = first k t := by
  induction t with
  | nil => rfl
  | cons e t ih =>
    by_cases h : owns map p e
    · have ⟨h1, h2⟩ := keysOf_cons_owned map p e t h k hk
      simp [List.filter, h, first, h1, ih h2]
    · have h2 : k ∉ keysOf map p t := by simpa [keysOf, h] using hk
      simp [List.filter, h, first, ih h2]

/-- For every key the user did not touch (not among `p`'s old keys or the
new ones), the compositor runs the same action as before: the edit is in
place, so no other entry gains or loses precedence. -/
theorem first_unchanged (map : P → Option A) (p : P) (a : A) (ks : List K) (k : K)
    (t : List (Entry P A K)) (hold : k ∉ keysOf map p t) (hnew : k ∉ ks) :
    first k (setKeys map p a ks t) = first k t := by
  induction t with
  | nil => simp [setKeys, first, hnew]
  | cons e t ih =>
    by_cases h : owns map p e
    · have ⟨h1, h2⟩ := keysOf_cons_owned map p e t h k hold
      simp [setKeys, h, first, hnew, h1, first_filter map p k t h2]
    · have h2 : k ∉ keysOf map p t := by simpa [keysOf, h] using hold
      simp [setKeys, h, first, ih h2]

/-- When no entry outside `p` binds `k`, a key set for `p` runs `p`'s
action: what the interface shows is what the compositor does. -/
theorem shown_is_run (map : P → Option A) (p : P) (a : A) (ks : List K) (k : K)
    (hk : k ∈ ks) (t : List (Entry P A K))
    (free : ∀ e ∈ t, owns map p e = false → k ∉ e.keys) :
    first k (setKeys map p a ks t) = some a := by
  induction t with
  | nil => simp [setKeys, first, hk]
  | cons e t ih =>
    by_cases h : owns map p e
    · simp [setKeys, h, first, hk]
    · have he : k ∉ e.keys := free e (List.mem_cons_self) (by simpa using h)
      have ht : ∀ e ∈ t, owns map p e = false → k ∉ e.keys :=
        fun e' m => free e' (List.mem_cons_of_mem _ m)
      simp [setKeys, h, first, he, ih ht]

/-! ## R4. A desktop file's shortcut: imported or not, the same keys

`registry.rs` (`mark_caelum`) treats a desktop file's shortcut `p` as
Caelum's only while the table has an entry of `p`. Otherwise its keys
follow kglobalacceld (the `[services]` entry of `kglobalshortcutsrc` when
there is one, else the file's `X-KDE-Shortcuts`), the service grabs them,
and a press runs `p`'s Caelum action through the compositor. The importer
(`plasma::shortcuts`) seeds an entry with those same keys when they are
not empty. So a table imported before the importer read desktop files
(the user's), one imported after, and one whose import left `p` out all
give `p` the keys kglobalacceld gives it, and either way a press runs
`map p`. -/

/-- kglobalacceld's keys for a desktop file's shortcut: the rc entry
(`none` is the empty list) or the file's defaults. -/
def rule (rc : Option (List K)) (defaults : List K) : List K := rc.getD defaults

/-- What the service shows (and the compositor or the service runs) for `p`. -/
def effective (map : P → Option A) (p : P) (t : List (Entry P A K))
    (rc : Option (List K)) (defaults : List K) : List K :=
  if t.any (owns map p) then keysOf map p t else rule rc defaults

/-- The importer's entry for `p` (`kde = "<id>/<name>"`). -/
def seed (p : P) (a : A) (rc : Option (List K)) (defaults : List K) : List (Entry P A K) :=
  if rule rc defaults = [] then [] else [⟨rule rc defaults, a, some p⟩]

theorem keysOf_unowned (map : P → Option A) (p : P) (t : List (Entry P A K))
    (h : t.any (owns map p) = false) : keysOf map p t = [] := by
  induction t with
  | nil => rfl
  | cons e t ih =>
    have he : owns map p e = false := by
      cases hx : owns map p e
      · rfl
      · simp [List.any, hx] at h
    have ht : t.any (owns map p) = false := by
      simp only [List.any, he, Bool.false_or] at h; exact h
    simp [keysOf, he, ih ht]

/-- **R4**: with no entry of `p` in the rest of the table, importing `p`
and not importing it give the same keys, kglobalacceld's. -/
theorem import_agrees (map : P → Option A) (p : P) (a : A) (hp : map p = some a)
    (rc : Option (List K)) (defaults : List K) (t : List (Entry P A K))
    (ht : t.any (owns map p) = false) :
    effective map p (seed p a rc defaults ++ t) rc defaults = rule rc defaults ∧
      effective map p t rc defaults = rule rc defaults := by
  refine ⟨?_, by simp [effective, ht]⟩
  by_cases hr : rule rc defaults = []
  · simp [seed, hr, effective, ht]
  · have hn : owns map p (⟨rule rc defaults, a, some p⟩ : Entry P A K) = true := by
      simp [owns, hp]
    simp [seed, hr, effective, hn, keysOf, keysOf_unowned map p t ht]

/-- Either way a press runs `map p`: an entry of `p` carries that action. -/
theorem same_action (map : P → Option A) (p : P) (e : Entry P A K)
    (h : owns map p e = true) : map p = some e.act := by
  simp [owns] at h; exact h.2

end Lens

/-! ## R3. Two stages are one registry

Plasma has one registry: a key runs the present shortcut with the lowest
serial, and KWin's own actions are registered before any application's.
Caelum's compositor checks its own table, then the service's grabs, where
the service gives each key to its lowest-serial runtime shortcut. Model
both as first matches in an ordered list: Caelum's entries in table order,
then the runtime shortcuts sorted by serial. -/

section Stages

variable {K T : Type} [DecidableEq K]

/-- First item in `l` whose keys contain `k`. -/
def firstOf (keys : T → List K) (k : K) : List T → Option T
  | [] => none
  | x :: t => if k ∈ keys x then some x else firstOf keys k t

theorem firstOf_append (keys : T → List K) (k : K) (a b : List T) :
    firstOf keys k (a ++ b) = (firstOf keys k a).or (firstOf keys k b) := by
  induction a with
  | nil => simp [firstOf]
  | cons x t ih => by_cases h : k ∈ keys x <;> simp [firstOf, h, ih]

/-- **R3.** Looking in Caelum's table first and then in the grab table is
the single registry with Caelum's entries ranked before every runtime
shortcut. -/
theorem two_stage_is_registry (keys : T → List K) (k : K) (caelum bySerial : List T) :
    (match firstOf keys k caelum with
      | some x => some x
      | none => firstOf keys k bySerial) = firstOf keys k (caelum ++ bySerial) := by
  rw [firstOf_append]; cases firstOf keys k caelum <;> rfl

end Stages

end RuntimeShortcuts

#print axioms RuntimeShortcuts.paired
#print axioms RuntimeShortcuts.lost_releases_all
#print axioms RuntimeShortcuts.put_get
#print axioms RuntimeShortcuts.get_put
#print axioms RuntimeShortcuts.first_unchanged
#print axioms RuntimeShortcuts.shown_is_run
#print axioms RuntimeShortcuts.two_stage_is_registry
#print axioms RuntimeShortcuts.import_agrees
#print axioms RuntimeShortcuts.same_action
