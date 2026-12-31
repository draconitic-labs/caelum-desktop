/-
  Caelum session manager and lock screen: design proofs.

  Each theorem backs one decision; the comment above it names the decision.
  Core Lean 4 only (no Mathlib): `lean Session.lean` checks it.
-/

namespace CaelumSession

/-! ## S1. Socket handoff: the session binds the Wayland socket

Sequential start (wait for the compositor, then import the environment,
start the target and let the shell initialise) takes `c + x`, where `c` is
the compositor's start-up until it serves clients and `x` the rest of the
chain. When the session binds the listening socket itself and hands the fd
to the compositor, clients may connect as soon as the compositor has
adopted the fd (time `h ≤ c`); the kernel queues them until it serves. The
chain then runs beside the compositor's start-up, and the session is ready
at `max c (h + x)`. -/

/-- Handoff is never slower than the sequential start. -/
theorem handoff_never_slower (c h x : Nat) (hc : h ≤ c) :
    max c (h + x) ≤ c + x := by
  omega

/-- The exact saving: the shorter of the chain and the compositor's
start-up after adoption. With `x` (shell start, ~tens of ms) shorter than
`c - h` (DRM, EGL, libinput: hundreds of ms) the whole chain leaves the
critical path. -/
theorem handoff_saving (c h x : Nat) (hc : h ≤ c) :
    (c + x) - max c (h + x) = min x (c - h) := by
  omega

/-- Boundary: a compositor that ignores the handed-off fd binds its own
socket and announces it at `h = c`; the session then runs the sequential
schedule and loses nothing. -/
theorem no_handoff_no_loss (c x : Nat) :
    max c (c + x) = c + x := by
  omega

/-! ## S2. Restoring the systemd user manager's environment

`UnsetAndSetEnvironment(unset, set)` unsets `unset` and then applies `set`
in order ("the set list overrides the unset list", systemd's D-Bus API).
Decision: snapshot the manager's `Environment` property before importing,
and at logout call it with every currently set name as `unset` and the
snapshot as `set`. -/

abbrev Env (K V : Type) := K → Option V

/-- Applies `NAME=value` assignments in order; later ones win. -/
def applySet {K V : Type} [DecidableEq K] : List (K × V) → Env K V → Env K V
  | [], e => e
  | (k, v) :: rest, e => applySet rest (fun j => if j = k then some v else e j)

def unsetAll {K V : Type} [DecidableEq K] (u : List K) (e : Env K V) : Env K V :=
  fun j => if j ∈ u then none else e j

def unsetAndSet {K V : Type} [DecidableEq K] (u : List K) (s : List (K × V)) (e : Env K V) :
    Env K V :=
  applySet s (unsetAll u e)

/-- Two environments that agree everywhere stay equal under `applySet`. -/
theorem applySet_congr {K V : Type} [DecidableEq K] (s : List (K × V)) :
    ∀ e e' : Env K V, (∀ j, e j = e' j) → ∀ j, applySet s e j = applySet s e' j := by
  induction s with
  | nil => intro e e' h j; exact h j
  | cons kv rest ih =>
    intro e e' h j
    obtain ⟨k, v⟩ := kv
    apply ih
    intro i
    split <;> simp_all

/-- The restore is exact: if `u` lists every name set now, the result is the
snapshot (the snapshot's assignments applied to an empty environment),
whatever the session and anything else did to the manager meanwhile. -/
theorem restore_exact {K V : Type} [DecidableEq K] (u : List K) (snap : List (K × V))
    (now : Env K V) (cover : ∀ j, (now j).isSome → j ∈ u) :
    ∀ j, unsetAndSet u snap now j = applySet snap (fun _ => none) j := by
  apply applySet_congr
  intro j
  simp only [unsetAll]
  split
  · rfl
  · rename_i hj
    cases h : now j with
    | none => rfl
    | some v => exact absurd (cover j (by simp [h])) hj

/-- Boundary: unsetting only the names the session imported deletes a value
the manager had before (its own `PATH`, say). Name 0 held 1; the session
imported 0 = 2; unsetting [0] leaves nothing instead of 1. -/
theorem unset_imported_loses_preexisting :
    ∃ (old : Env Nat Nat), old 0 = some 1 ∧
      unsetAll [0] (applySet [(0, 2)] old) 0 ≠ old 0 := by
  refine ⟨fun _ => some 1, rfl, ?_⟩
  simp [unsetAll]

/-! ## S3. XDG autostart: `Caelum:KDE` keeps Plasma's set

Desktop Entry Specification §6: the names in `XDG_CURRENT_DESKTOP` are
considered in order; the first found in `OnlyShowIn` shows the entry, the
first found in `NotShowIn` hides it; with no match the entry is shown
unless it has `OnlyShowIn`. -/

def shown {D : Type} [DecidableEq D] (only notIn : List D) (hasOnly : Bool) : List D → Bool
  | [] => !hasOnly
  | n :: rest => if n ∈ only then true else if n ∈ notIn then false else shown only notIn hasOnly rest

/-- Decision: prefixing `Caelum` to Plasma's `KDE` changes nothing for an
entry that does not mention `Caelum`, so Caelum starts exactly what Plasma's
rule starts, minus the explicit skip list. -/
theorem prefix_transparent {D : Type} [DecidableEq D] (only notIn : List D) (hasOnly : Bool)
    (n : D) (rest : List D) (h1 : n ∉ only) (h2 : n ∉ notIn) :
    shown only notIn hasOnly (n :: rest) = shown only notIn hasOnly rest := by
  simp [shown, h1, h2]

/-- And an entry can leave Caelum alone while Plasma keeps it:
`NotShowIn=Caelum` hides it whatever follows in the list. -/
theorem caelum_opt_out {D : Type} [DecidableEq D] (only notIn : List D) (hasOnly : Bool)
    (n : D) (rest : List D) (h1 : n ∉ only) (h2 : n ∈ notIn) :
    shown only notIn hasOnly (n :: rest) = false := by
  simp [shown, h1, h2]

/-! ## L1. A lock is left only through authentication

The states the owner can see: the desktop (`unlocked`), the lock screen
(`locked`), and the session gone (`ended`, back to the login screen).
Events: the locker's PAM success (`authOk`, the only place it sends
`unlock_and_destroy`), a failed attempt, the locker crashing or being
respawned, logind's `Unlock` signal (privileged: polkit or root), and the
compositor crashing. ext-session-lock guarantees a dead locker leaves the
session locked. The session's policy: restart a crashed compositor only
when unlocked; while locked, end the session (fail closed). -/

inductive St | unlocked | locked | ended
  deriving DecidableEq

inductive Ev | lockReq | authOk | authFail | lockerCrash | lockerRespawn | logindUnlock | compCrash
  deriving DecidableEq

def step : St → Ev → St
  | .unlocked, .lockReq => .locked
  | .unlocked, _ => .unlocked          -- a compositor crash here restarts it
  | .locked, .authOk => .unlocked
  | .locked, .logindUnlock => .unlocked
  | .locked, .compCrash => .ended      -- never restart into an unlocked desktop
  | .locked, _ => .locked              -- failures, crashes and respawns keep it locked
  | .ended, _ => .ended

def run (s : St) : List Ev → St
  | [] => s
  | e :: es => run (step s e) es

theorem ended_absorbs : ∀ es, run .ended es = .ended := by
  intro es
  induction es with
  | nil => rfl
  | cons e es ih => simp [run, step, ih]

/-- Safety: from the lock screen the desktop comes back only after a PAM
success or a privileged logind unlock; no crash or respawn sequence does it. -/
theorem unlock_needs_auth :
    ∀ es, run .locked es = .unlocked → Ev.authOk ∈ es ∨ Ev.logindUnlock ∈ es := by
  intro es
  induction es with
  | nil => intro h; cases h
  | cons e es ih =>
    intro h
    cases e with
    | authOk => exact Or.inl (List.mem_cons_self ..)
    | logindUnlock => exact Or.inr (List.mem_cons_self ..)
    | compCrash => simp [run, step, ended_absorbs] at h
    | lockReq =>
      rcases ih h with h' | h' <;> simp [h']
    | authFail =>
      rcases ih h with h' | h' <;> simp [h']
    | lockerCrash =>
      rcases ih h with h' | h' <;> simp [h']
    | lockerRespawn =>
      rcases ih h with h' | h' <;> simp [h']

/-- Boundary: the naive policy "always restart a crashed compositor" (what a
socket-holding wrapper does) unlocks without authentication in one event. -/
def stepNaive : St → Ev → St
  | .locked, .compCrash => .unlocked
  | s, e => step s e

theorem naive_restart_unlocks : stepNaive .locked .compCrash = .unlocked := rfl

end CaelumSession
