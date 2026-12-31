/-
The user's first login under Caelum against what Plasma starts.
Core Lean 4 only. Check: `lean proofs/FirstLogin.lean`.

A. Autostart entries marked `X-systemd-skip` (a systemd unit does the job):
   Caelum's old rule ran them all; the new one runs one iff Plasma's units
   run its program and Caelum's session units don't.
B. The environment layers: login environment, Plasma's env scripts,
   Caelum's own variables, the user's `[session.environment]`.
C. Fedora's `loginMode=default`: who saves the open apps at logout.
-/

namespace FirstLogin

/-! ## A. Each job once, and only where Plasma runs it -/

/-- An autostart entry: its `X-systemd-skip` flag and its program. -/
structure Entry where
  skip : Bool
  prog : Nat

/-- How often a 0/1 runner counts. -/
def once (b : Bool) : Nat := if b then 1 else 0

/-- Plasma: systemd's generator runs every entry without the flag; the
units of Plasma's session (`P`: their programs) run theirs. -/
def plasmaRuns (P : Nat → Bool) (e : Entry) : Nat :=
  once (!e.skip) + once (e.skip && P e.prog)

/-- Caelum's old rule: autostart runs every entry (shown, not skipped by
the list), and the units of Caelum's session (`C`) run theirs. -/
def oldRuns (C : Nat → Bool) (e : Entry) : Nat :=
  1 + once (e.skip && C e.prog)

/-- Caelum's new rule (`autostart::decide`): a skip entry runs from
autostart iff Plasma's units run its program and Caelum's don't. -/
def autostarts (P C : Nat → Bool) (e : Entry) : Bool :=
  if e.skip then P e.prog && !C e.prog else true

def newRuns (P C : Nat → Bool) (e : Entry) : Nat :=
  once (autostarts P C e) + once (e.skip && C e.prog)

/-- Counterexample to the old rule: `kunifiedpush-distributor`, whose unit
`graphical-session.target` wants, ran twice. -/
theorem old_rule_runs_twice (C : Nat → Bool) (e : Entry) (hs : e.skip = true)
    (hc : C e.prog = true) : oldRuns C e = 2 := by
  simp [oldRuns, once, hs, hc]

/-- Counterexample to the old rule: `localsearch-3`, whose unit no Plasma
target pulls in, ran under Caelum and never in Plasma. -/
theorem old_rule_runs_foreign (P C : Nat → Bool) (e : Entry) (hs : e.skip = true)
    (hp : P e.prog = false) (hc : C e.prog = false) :
    oldRuns C e = 1 ∧ plasmaRuns P e = 0 := by
  simp [oldRuns, plasmaRuns, once, hs, hp, hc]

/-- New rule: a skip entry runs at most once. -/
theorem skip_at_most_once (P C : Nat → Bool) (e : Entry) (hs : e.skip = true) :
    newRuns P C e ≤ 1 := by
  cases hp : P e.prog <;> cases hc : C e.prog <;>
    simp [newRuns, autostarts, once, hs, hp, hc]

/-- New rule: when every program Caelum's units run is one Plasma's run
too (Caelum's target wants Plasma's own units, or generic ones), a skip
entry runs under Caelum exactly as often as in Plasma. -/
theorem skip_matches_plasma (P C : Nat → Bool) (e : Entry) (hs : e.skip = true)
    (hCP : ∀ p, C p = true → P p = true) : newRuns P C e = plasmaRuns P e := by
  cases hp : P e.prog <;> cases hc : C e.prog
  · simp [newRuns, plasmaRuns, autostarts, once, hs, hp, hc]
  · have := hCP _ hc; simp [hp] at this
  · simp [newRuns, plasmaRuns, autostarts, once, hs, hp, hc]
  · simp [newRuns, plasmaRuns, autostarts, once, hs, hp, hc]

/-- Boundary of the last theorem: a unit only Caelum's session pulls in
runs its job where Plasma doesn't. (None of the units the target wants is
like that: each is wanted by a Plasma target too.) -/
theorem caelum_only_unit (P C : Nat → Bool) (e : Entry) (hs : e.skip = true)
    (hp : P e.prog = false) (hc : C e.prog = true) :
    newRuns P C e = 1 ∧ plasmaRuns P e = 0 := by
  simp [newRuns, plasmaRuns, autostarts, once, hs, hp, hc]

/-- Entries without the flag are decided as before. -/
theorem plain_unchanged (P C : Nat → Bool) (e : Entry) (hs : e.skip = false) :
    autostarts P C e = true ∧ newRuns P C e = 1 := by
  simp [newRuns, autostarts, once, hs]

/-- A masked unit is pulled in by no target, so it is in neither set: the
job then runs in neither session. -/
theorem masked_runs_nowhere (P C : Nat → Bool) (e : Entry) (hs : e.skip = true)
    (hp : P e.prog = false) (hc : C e.prog = false) :
    newRuns P C e = 0 ∧ plasmaRuns P e = 0 := by
  simp [newRuns, plasmaRuns, autostarts, once, hs, hp, hc]

/-! ## B. The environment layers

An environment is a partial map; `over a b` is `a` on top of `b`. -/

abbrev Env := String → Option String

def over (top base : Env) : Env := fun k =>
  match top k with
  | some v => some v
  | none => base k

/-- The session environment: the user over Caelum over the scripts over
the login environment (`main.rs`: `source_plasma_env`, then `env::build`). -/
def session (owner caelum scripts login : Env) : Env :=
  over owner (over caelum (over scripts login))

theorem user_wins (o c s l : Env) (k : String) (v : String) (h : o k = some v) :
    session o c s l k = some v := by
  simp [session, over, h]

/-- `XDG_CURRENT_DESKTOP` stays Caelum's whatever a script exports. -/
theorem caelum_over_scripts (o c s l : Env) (k : String) (v : String)
    (ho : o k = none) (hc : c k = some v) : session o c s l k = some v := by
  simp [session, over, ho, hc]

/-- A variable only a script sets (`GDK_CORE_DEVICE_EVENTS`) arrives. -/
theorem scripts_fill (o c s l : Env) (k : String) (v : String)
    (ho : o k = none) (hc : c k = none) (hs : s k = some v) :
    session o c s l k = some v := by
  simp [session, over, ho, hc, hs]

/-- Scripts only set (`sourceFiles` never unsets): a login variable no
layer above names is kept. -/
theorem login_kept (o c s l : Env) (k : String) (v : String)
    (ho : o k = none) (hc : c k = none) (hs : s k = none) (hl : l k = some v) :
    session o c s l k = some v := by
  simp [session, over, ho, hc, hs, hl]

/-- `env::build` prepends `kdedefaults` to `XDG_CONFIG_DIRS` unless it is
there. -/
def prepend (kd : String) (dirs : List String) : List String :=
  if kd ∈ dirs then dirs else kd :: dirs

/-- Every directory the scripts put in `XDG_CONFIG_DIRS` (Fedora's
kde-settings profile) survives the prepend. -/
theorem profile_kept (kd d : String) (dirs : List String) (h : d ∈ dirs) :
    d ∈ prepend kd dirs := by
  unfold prepend
  split
  · exact h
  · exact List.mem_cons_of_mem _ h

/-! ## C. One saver of the open apps

`loginMode` as the shell and `plasma-shutdown` read it: the first config
directory that sets the key, else the default. -/

inductive Mode where
  | restorePreviousLogout | restoreSavedSession | emptySession | other
  deriving DecidableEq

/-- The effective string: the user's file over the profile's. -/
def effective (user profile : Option Mode) : Mode :=
  match user with
  | some m => m
  | none => match profile with
    | some m => m
    | none => .restorePreviousLogout

/-- `ending::save` (and `shutdown.cpp`): a string comparison. -/
def saves (m : Mode) : Bool := m == .restorePreviousLogout

/-- `restore.cpp` reads the kcfg enum: an unknown value becomes the
default, `restorePreviousLogout`. -/
def restores (m : Mode) : Bool := m != .emptySession

/-- Fedora's `default` (an `other` value) visible: no save, as in Plasma. -/
theorem profile_visible_no_save : saves (effective none (some .other)) = false := by
  decide

/-- The bug: the profile hidden from the shell, so the shell saves; Plasma,
which does see the profile, restores what was saved. -/
theorem profile_hidden_saves_and_plasma_restores :
    saves (effective none none) = true ∧ restores (effective none (some .other)) = true := by
  decide

/-- The user's own choice still wins in both sessions. -/
theorem user_choice_wins (m : Mode) (p : Option Mode) : effective (some m) p = m := rfl

/-! ## D. One service per bus name

systemd loads one service per bus name and refuses another that claims a
loaded one's (`service.c`: "Two services allocated for the same bus name,
refusing operation"). `loaded` is whatever the manager has loaded, in any
order: with linger, what a Plasma session left behind. -/

structure Svc where
  id : Nat
  bus : Option Nat

def refused (loaded : List Svc) (u : Svc) : Bool :=
  match u.bus with
  | none => false
  | some b => loaded.any (fun l => l.bus == some b && l.id != u.id)

/-- The bug: `plasma-kded6` loaded (a Plasma session, linger), then
`caelum-kded` with the same name is refused. -/
theorem shared_claim_refused (loaded : List Svc) (l u : Svc) (b : Nat)
    (hl : l ∈ loaded) (hlb : l.bus = some b) (hub : u.bus = some b)
    (hid : l.id ≠ u.id) : refused loaded u = true := by
  simp only [refused, hub]
  exact List.any_eq_true.mpr ⟨l, hl, by simp [hlb, hid]⟩

/-- `caelum-kded` claims no name (it waits for kded6 with `gdbus wait`):
never refused, whatever is loaded. -/
theorem no_claim_never_refused (loaded : List Svc) (u : Svc) (h : u.bus = none) :
    refused loaded u = false := by
  simp [refused, h]

/-- `caelum-kglobalaccel`, `caelum-portal`: a name no other installed unit
claims is never refused, in any order. -/
theorem unique_claim_loads (loaded : List Svc) (u : Svc) (b : Nat)
    (hub : u.bus = some b) (huniq : ∀ l ∈ loaded, l.bus = some b → l.id = u.id) :
    refused loaded u = false := by
  simp only [refused, hub]
  apply List.any_eq_false.mpr
  intro l hl
  by_cases h : l.bus = some b
  · simp [h, huniq l hl h]
  · simp [h]

/-! ## E. The logout sound holds the end back, at most 5 s, once

ksmserver (`logout.cpp`) ends the session when `exitkde` has played or
after 5 s. `len` is the sound's length in ms, `none` when nothing plays. -/

def wait (len : Option Nat) : Nat :=
  match len with
  | none => 0
  | some l => min l 5000

theorem wait_at_most_5s (len : Option Nat) : wait len ≤ 5000 := by
  cases len with
  | none => simp [wait]
  | some l => exact Nat.min_le_right l 5000

theorem wait_whole_sound (l : Nat) (h : l ≤ 5000) : wait (some l) = l :=
  Nat.min_eq_left h

/-- The shell's state: the choice waiting for the sound, and the requests
sent to the compositor. -/
structure Leaving where
  waiting : Option Nat
  sent : List Nat

/-- A choice (Log Out, Restart, Shut Down) once the apps have gone: with a
sound it waits; without, it is sent at once; while one waits, ignored. -/
def choose (s : Leaving) (sound : Bool) (c : Nat) : Leaving :=
  match s.waiting with
  | some _ => s
  | none => if sound then { s with waiting := some c } else { s with sent := s.sent ++ [c] }

/-- The sound's timer. -/
def played (s : Leaving) : Leaving :=
  match s.waiting with
  | none => s
  | some c => { waiting := none, sent := s.sent ++ [c] }

theorem first_choice_once (c d : Nat) :
    played (choose (choose ⟨none, []⟩ true c) true d) = ⟨none, [c]⟩ := rfl

theorem no_sound_at_once (c : Nat) : choose ⟨none, []⟩ false c = ⟨none, [c]⟩ := rfl

end FirstLogin
