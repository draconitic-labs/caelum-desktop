/-
  Caelum gaps: Plasma's session services under Caelum, and session restore.
  Check: lean proofs/SessionServices.lean
  (Lean 4.36.0, core only, no Mathlib, no `sorry`, no axioms).

  Four models, each tied to one decision:

  A. The tray watcher name under D-Bus queueing. kded6 queues for
     `org.kde.StatusNotifierWatcher` whether or not its watcher module
     loads (kded.cpp `main`: `registerService(name, QueueService)` for every
     module's `X-KDE-DBus-ServiceName`). So disabling the module under
     Caelum would leave kded owning the name with nothing behind it after
     the shell restarts. Decision: keep the module; the shell owns the name
     first and kded waits in the queue (standby).
  B. The leave sequence's outcome, after KWin 6.8.4
     `SessionManager::closeWaylandWindows`: proceed when every window has
     closed, on "Log Out Anyway", or at 2 min; cancel on "Cancel Logout" or
     a dismissed notice, which exists only from 10 s.
  C. Save and restore: `plasma-fallback-session-save` and `-restore`.
  D. The power key, with and without the logind block inhibitor.
  E. Plasma's session names (`org.kde.LogoutPrompt`, `org.kde.Shutdown`):
     who answers a call, by how the shell and caelum-session take the
     names; what becomes of a call while the shell is away; and which
     request saves the session, by `loginMode` (plasma-shutdown 6.8.4).
  F. Device notices when something is plugged in: kded6's and the shell's.
  G. The nested test harness: whether the processes under a test (its
     session, the private bus, the stand-in compositor and lock screen)
     end however the test or session ends, by each one's parent-death
     signal after exec.
-/

/-! ## A. One watcher, always answered -/

/-- The bus's queue for one well-known name: the head is the primary owner,
  the rest wait. Each entry records whether that connection serves the
  watcher object (`true`) or merely holds the name. -/
abbrev Queue := List (Nat × Bool)

/-- Request with queueing (no `DoNotQueue`), and the current owner not
  allowing replacement, as both the shell (`ReplaceExisting` only) and
  kded6 (`DontAllowReplacement`) do: an empty queue makes the caller the
  owner, otherwise it waits at the back. -/
def request (q : Queue) (c : Nat × Bool) : Queue := q ++ [c]

/-- A connection drops the name (exits, crashes, restarts). -/
def release (q : Queue) (id : Nat) : Queue := q.filter (fun c => c.1 != id)

def owner (q : Queue) : Option (Nat × Bool) := q.head?

/-- Every queued connection serves the object. -/
def allServe (q : Queue) : Prop := ∀ c ∈ q, c.2 = true

theorem request_keeps (q : Queue) (c : Nat × Bool) (h : allServe q) (hc : c.2 = true) :
    allServe (request q c) := by
  intro x hx
  simp [request] at hx
  cases hx with
  | inl h1 => exact h x h1
  | inr h2 => subst h2; exact hc

theorem release_keeps (q : Queue) (id : Nat) (h : allServe q) : allServe (release q id) := by
  intro x hx
  simp [release, List.mem_filter] at hx
  exact h x hx.1

/-- Exclusive and answered: whenever anyone holds the name, exactly the head
  owns it, and it serves the watcher, as long as everyone who queues
  serves (the shell, and kded6 with its module loaded). -/
theorem owner_serves (q : Queue) (h : allServe q) (o : Nat × Bool) (ho : owner q = some o) :
    o.2 = true := by
  cases q with
  | nil => simp [owner] at ho
  | cons x xs =>
    simp [owner] at ho
    subst ho
    exact h x (by simp)

/-- After the shell (1) restarts with kded6 (2) queued behind it, kded6
  owns the name and the restarted shell waits: still one answering owner. -/
theorem shell_restart_with_standby :
    owner (request (release (request [(1, true)] (2, true)) 1) (1, true)) = some (2, true) := by
  decide

/-- The counterexample behind keeping the module: kded6 queued without its
  module (`false`), the shell restarts, and the owner serves nothing. -/
theorem disabled_module_breaks_the_tray :
    owner (request (release (request [(1, true)] (2, false)) 1) (1, true)) = some (2, false) := by
  decide

/-! ## B. The leave sequence decides once, and by 2 minutes -/

/-- What the person did with the "did not close" notice, if anything. -/
inductive Notice | none | cancel | anyway | dismissed
  deriving DecidableEq

inductive Outcome | wait | proceed | cancel
  deriving DecidableEq

/-- `t` ms since the windows were asked to close, `left` windows still
  open, `n` the notice answer (it can only exist from 10 000 ms on).
  KWin: all closed → true; "Log Out Anyway" → true; "Cancel Logout" or the
  notice closed → false; 120 000 ms → true. -/
def outcome (t left : Nat) (n : Notice) : Outcome :=
  if left = 0 then .proceed
  else if n = .anyway then .proceed
  else if 10000 ≤ t ∧ (n = .cancel ∨ n = .dismissed) then .cancel
  else if 120000 ≤ t then .proceed
  else .wait

/-- Nothing ends the session before the windows close, except the person
  choosing to or the 2 minute cap. -/
theorem no_early_end (t left : Nat) (n : Notice) (h : outcome t left n = .proceed) :
    left = 0 ∨ n = .anyway ∨ 120000 ≤ t := by
  unfold outcome at h
  by_cases h1 : left = 0
  · exact Or.inl h1
  · by_cases h2 : n = .anyway
    · exact Or.inr (Or.inl h2)
    · simp [h1, h2] at h
      by_cases h3 : 10000 ≤ t ∧ (n = .cancel ∨ n = .dismissed)
      · simp [h3] at h
      · simp [h3] at h
        by_cases h4 : 120000 ≤ t
        · exact Or.inr (Or.inr h4)
        · simp [h4] at h

/-- It is decided by 2 minutes whatever happens (the cap can't be waited
  past). -/
theorem decided_by_two_minutes (t left : Nat) (n : Notice) (h : 120000 ≤ t) :
    outcome t left n ≠ .wait := by
  unfold outcome
  by_cases h1 : left = 0
  · simp [h1]
  · by_cases h2 : n = .anyway
    · simp [h1, h2]
    · by_cases h3 : 10000 ≤ t ∧ (n = .cancel ∨ n = .dismissed)
      · simp [h1, h2, h3]
      · simp [h1, h2, h3, h]

/-- A cancel needs the notice, which is only shown from 10 s on. -/
theorem cancel_needs_the_notice (t left : Nat) (n : Notice) (h : outcome t left n = .cancel) :
    10000 ≤ t := by
  unfold outcome at h
  by_cases h1 : left = 0
  · simp [h1] at h
  · by_cases h2 : n = .anyway
    · simp [h1, h2] at h
    · by_cases h3 : 10000 ≤ t ∧ (n = .cancel ∨ n = .dismissed)
      · exact h3.1
      · simp [h1, h2, h3] at h
        by_cases h4 : 120000 ≤ t
        · simp [h4] at h
        · simp [h4] at h

/-! ## C. Save and restore launch each app once -/

/-- `plasma-fallback-session-save`: windows in order, each with the desktop
  file it resolved to (`none`: unresolved, skipped), first occurrences
  kept, `excludeApps` dropped. -/
def save (ws : List (Option String)) (excl : List String) : List String :=
  (ws.filterMap id).foldl (fun acc a => if a ∈ acc ∨ a ∈ excl then acc else acc ++ [a]) []

/-- `plasma-fallback-session-restore`: launch each saved app unless it is
  not launchable (no service, `NoDisplay`), autostart starts it, or
  ksmserver's XSMP session restores it. -/
def restore (saved : List String) (skip : String → Bool) : List String :=
  saved.filter (fun a => !skip a)

theorem save_fold_nodup (l : List String) (excl acc : List String) (h : acc.Nodup) :
    (l.foldl (fun acc a => if a ∈ acc ∨ a ∈ excl then acc else acc ++ [a]) acc).Nodup := by
  induction l generalizing acc with
  | nil => simpa using h
  | cons x xs ih =>
    simp only [List.foldl]
    apply ih
    by_cases hx : x ∈ acc ∨ x ∈ excl
    · simp [hx, h]
    · simp only [hx, ite_false]
      have hx1 : x ∉ acc := fun m => hx (Or.inl m)
      exact List.nodup_append.mpr ⟨h, by simp, by
        intro a ha b hb
        simp at hb
        subst hb
        intro e
        subst e
        exact hx1 ha⟩

/-- No app is saved twice, so none is started twice by the restore. -/
theorem save_nodup (ws : List (Option String)) (excl : List String) : (save ws excl).Nodup :=
  save_fold_nodup _ excl [] List.nodup_nil

theorem save_fold_excl (l : List String) (excl acc : List String) (h : ∀ a ∈ acc, a ∉ excl) :
    ∀ a ∈ l.foldl (fun acc a => if a ∈ acc ∨ a ∈ excl then acc else acc ++ [a]) acc, a ∉ excl := by
  induction l generalizing acc with
  | nil => simpa using h
  | cons x xs ih =>
    simp only [List.foldl]
    apply ih
    by_cases hx : x ∈ acc ∨ x ∈ excl
    · simp [hx]; exact h
    · simp only [hx, ite_false]
      intro a ha
      simp at ha
      cases ha with
      | inl h1 => exact h a h1
      | inr h2 => subst h2; exact fun m => hx (Or.inr m)

/-- `excludeApps` is honoured. -/
theorem save_excludes (ws : List (Option String)) (excl : List String) :
    ∀ a ∈ save ws excl, a ∉ excl :=
  save_fold_excl _ excl [] (by simp)

/-- The restore never starts what autostart starts: with `skip` covering
  the autostart names, the two sets are disjoint. -/
theorem restore_avoids_autostart (saved : List String) (skip : String → Bool)
    (auto : List String) (h : ∀ a ∈ auto, skip a = true) :
    ∀ a ∈ restore saved skip, a ∉ auto := by
  intro a ha hm
  simp [restore, List.mem_filter] at ha
  have := h a hm
  simp [ha.2] at this

/-- And it starts every saved app it does not skip. -/
theorem restore_complete (saved : List String) (skip : String → Bool) (a : String)
    (h1 : a ∈ saved) (h2 : skip a = false) : a ∈ restore saved skip := by
  simp [restore, List.mem_filter, h1, h2]

/-! ## D. The power key -/

/-- powerdevil's `PowerButtonAction` codes that Caelum binds. -/
inductive Press | prompt | powerOff | suspend | hibernate | lock | nothing
  deriving DecidableEq

def binding (code : Nat) : Press :=
  if code = 1 then .suspend else if code = 2 then .hibernate
  else if code = 8 then .powerOff else if code = 16 then .prompt
  else if code = 32 then .lock else .nothing

/-- What one press does: without the block inhibitor logind acts first
  (`HandlePowerKey=poweroff`, the default here); with it, the binding. -/
def press (inhibited : Bool) (code : Nat) : Press :=
  if inhibited then binding code else .powerOff

/-- With the session holding the inhibitor and powerdevil's default (16),
  one press only opens the prompt. -/
theorem default_press_prompts : press true 16 = .prompt := by decide

/-- Without the inhibitor no setting helps: the machine powers off. -/
theorem uninhibited_powers_off (code : Nat) : press false code = .powerOff := by
  simp [press]

/-- Only the explicit "Shut down" setting (8) powers off on a press. -/
theorem only_shutdown_setting_powers_off (code : Nat) (h : press true code = .powerOff) :
    code = 8 := by
  simp only [press, binding, ite_true] at h
  by_cases h1 : code = 1 <;> simp [h1] at h
  by_cases h2 : code = 2 <;> simp [h2] at h
  by_cases h8 : code = 8
  · exact h8
  · simp [h8] at h
    by_cases h16 : code = 16 <;> simp [h16] at h
    by_cases h32 : code = 32 <;> simp [h32] at h

/-! ## E. Plasma's session names -/

inductive Session | plasma | caelum
  deriving DecidableEq

inductive Answer | plasmaProgram | caelumShell | caelumSession
  deriving DecidableEq

/-- Who answers a call to `org.kde.LogoutPrompt` or `org.kde.Shutdown`. A
  running owner answers first; otherwise the bus activates the name's
  service file, and a file in `~/.local/share/dbus-1/services` overrides
  Plasma's in `/usr/share`. `runtime`: the shell takes the names while it
  runs, only in a Caelum session (`bus::may_own_names`). `held`:
  caelum-session, which runs only as a Caelum session, queues for them
  behind the shell and owns them while the shell is away. `userFile`: an
  activation file for them installed in the user's directory. -/
def answers (s : Session) (shellUp runtime held userFile : Bool) : Answer :=
  if runtime && s == .caelum && shellUp then .caelumShell
  else if held && s == .caelum then .caelumSession
  else if userFile then .caelumShell else .plasmaProgram

/-- Taking the names at runtime leaves a Plasma session on the same
  account as it was. -/
theorem runtime_leaves_plasma_alone (up held : Bool) :
    answers .plasma up true held false = .plasmaProgram := by
  cases up <;> cases held <;> decide

/-- The counterexample: an activation file would also take over the
  Plasma session's calls. -/
theorem user_file_reaches_plasma (up runtime held : Bool) :
    answers .plasma up runtime held true = .caelumShell := by
  cases up <;> cases runtime <;> cases held <;> decide

/-- In a Caelum session with the shell up, the shell answers. -/
theorem caelum_reaches_the_shell (held : Bool) :
    answers .caelum true true held false = .caelumShell := by
  cases held <;> decide

/-- Without the session's copy, while the shell is down Plasma's programs
  answer (the cost the previous round left open). -/
theorem shell_down_falls_back : answers .caelum false true false false = .plasmaProgram := by decide

/-- With it, no call in a Caelum session reaches Plasma's programs, the
  shell up or not. -/
theorem caelum_never_reaches_plasma (up : Bool) :
    answers .caelum up true true false ≠ .plasmaProgram := by
  cases up <;> decide

inductive Owner | shell | session
  deriving DecidableEq

/-- The primary owner of a name both ask for (D-Bus spec, `RequestName`).
  The session asks first: it starts the shell's unit. The shell asks with
  REPLACE_EXISTING, which displaces an owner only if that owner asked with
  ALLOW_REPLACEMENT; otherwise the shell waits in the queue. A replaced
  owner that did not ask for DO_NOT_QUEUE goes back into the queue, so
  when the shell's connection closes the session owns the name again. -/
def heldBy (shellUp allowReplacement : Bool) : Owner :=
  if shellUp && allowReplacement then .shell else .session

/-- With ALLOW_REPLACEMENT the shell takes the names over. -/
theorem shell_takes_over : heldBy true true = .shell := by decide

/-- The counterexample: without it, the shell would wait behind the session
  and never get a call. -/
theorem without_allow_the_shell_waits : heldBy true false = .session := by decide

inductive Call | prompt | logout | logoutAndShutdown | logoutAndReboot | saveSession
  deriving DecidableEq

inductive Fate | toShell | ended | poweredOff | rebooted | dropped
  deriving DecidableEq

/-- A call the session holds: passed to the shell if it takes the names
  back within the wait; otherwise the calls that end the session without a
  prompt still do (powerdevil's critical-battery shutdown), and the rest are
  dropped: a prompt needs the shell to show it, the saved session needs the
  shell's list of windows. -/
def fate (c : Call) (shellBack : Bool) : Fate :=
  if shellBack then .toShell
  else match c with
    | .logout => .ended
    | .logoutAndShutdown => .poweredOff
    | .logoutAndReboot => .rebooted
    | .prompt | .saveSession => .dropped

/-- A prompt never ends the session unseen. -/
theorem prompts_never_act_unseen (back : Bool) :
    fate .prompt back = .toShell ∨ fate .prompt back = .dropped := by
  cases back <;> decide

/-- A call to leave is never lost, the shell back or not. -/
theorem leaving_is_never_lost (c : Call) (back : Bool)
    (h : c = .logout ∨ c = .logoutAndShutdown ∨ c = .logoutAndReboot) :
    fate c back ≠ .dropped := by
  rcases h with h | h | h <;> subst h <;> cases back <;> decide

inductive LoginMode | restorePreviousLogout | restoreSavedSession | emptySession
  deriving DecidableEq

inductive SaveWhen | atEnd | onRequest
  deriving DecidableEq

/-- `ksmServerComplete` saves at the end only for `restorePreviousLogout`;
  `saveSession` saves only for `restoreSavedSession`. -/
def saves : SaveWhen → LoginMode → Bool
  | .atEnd, .restorePreviousLogout => true
  | .onRequest, .restoreSavedSession => true
  | _, _ => false

/-- No login mode has two writers of the saved list. -/
theorem one_writer (m : LoginMode) : ¬ (saves .atEnd m = true ∧ saves .onRequest m = true) := by
  cases m <;> decide

/-- A session saved on request is never overwritten when a session ends. -/
theorem saved_session_survives_the_end : saves .atEnd .restoreSavedSession = false := by decide

/-! ## F. One notice per device -/

/-- Notices left on screen after something is plugged in. `usb`: kded6's
  `devicenotifications` posts "USB Device Detected" (a removable USB
  device). `volume`: the shell's Disks & Devices item sees a new volume and
  posts "Device connected". `dismiss`: the item then closes kded's notice,
  as Plasma's applet does (`dismissUsbDeviceAdded`). Assumes kded's notice
  is up before the volume appears (a USB device enumerates before its
  disk is probed). -/
def visible (usb volume dismiss : Bool) : Nat :=
  (if usb && !(volume && dismiss) then 1 else 0) + (if volume then 1 else 0)

/-- With the dismissal: exactly one notice whenever either would post. -/
theorem one_notice (usb volume : Bool) (h : (usb || volume) = true) :
    visible usb volume true = 1 := by
  cases usb <;> cases volume <;> simp_all [visible]

/-- Before it: a USB stick gave two. -/
theorem stick_gave_two : visible true true false = 2 := by decide

/-! ## G. Nothing outlives the test

Each process under the test gets a parent-death signal before exec
(`PR_SET_PDEATHSIG`): the session from the harness (`Run::start_with`), its
children from `child::harden` (SIGTERM). An exec that changes the SELinux
domain clears it (`unconfined_t` → `unconfined_dbusd_t` for dbus-daemon,
measured: a bus whose parent was SIGKILLed ran on under systemd --user).
A process dies with its parent if its signal is SIGKILL, or SIGTERM and it
reads SIGTERM (a session stuck before its event loop, or stopped, does
not). -/

inductive Sig | term | kill
  deriving DecidableEq

structure Link where
  sig : Option Sig
  readsTerm : Bool

/-- exec: a domain change clears the parent-death signal. -/
def exec (domainChange : Bool) (l : Link) : Link :=
  if domainChange then { l with sig := none } else l

def follows (l : Link) : Bool :=
  match l.sig with
  | some .kill => true
  | some .term => l.readsTerm
  | none => false

/-- Every process in a chain below a dead one dies. -/
def allDie : List Link → Bool
  | [] => true
  | l :: ls => follows l && allDie ls

theorem domain_change_loses_the_signal (l : Link) : follows (exec true l) = false := by
  simp [exec, follows]

/-- Before: session (SIGTERM) → `sh` supervisor (SIGTERM, a trap) →
dbus-daemon (exec'd into its own domain). Killing the supervisor alone
leaves the bus. -/
def bus0 : Link := exec true ⟨some .term, true⟩

theorem supervisor_killed_orphans_the_bus : allDie [bus0] = false := by decide

/-- And a test killed while its session hangs leaves session and bus. -/
theorem hung_session_outlived_its_test :
    allDie [⟨some .term, false⟩, ⟨some .term, true⟩, bus0] = false := by decide

/-- Now: session (SIGKILL from the harness) → dbus-daemon in the session's
domain (SIGTERM, which it reads), and the stand-in compositor and lock
screen (SIGTERM, which they read). Whichever of test or session dies, and
whether or not the session reads signals, everything under it dies. -/
def busNow : Link := exec false ⟨some .term, true⟩

theorem test_death_ends_everything (healthy : Bool) :
    allDie [⟨some .kill, healthy⟩, busNow] = true ∧
    allDie [⟨some .kill, healthy⟩, ⟨some .term, true⟩] = true := by
  cases healthy <;> decide

theorem session_death_ends_everything : allDie [busNow] = true ∧ allDie [⟨some .term, true⟩] = true := by
  decide
