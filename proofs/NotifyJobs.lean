/-!
# Job progress and notification settings

Lean 4.36.0, core only
(no Mathlib). Check with `lean proofs/NotifyJobs.lean`
(exit 0, no `sorry`).

Plasma references are to plasma-workspace 6.8.4
(`libnotificationmanager/job_p.cpp`, `notificationfilterproxymodel.cpp`,
`notificationgroupcollapsingproxymodel.cpp`, `applets/notifications/
global/Globals.qml`, `NotificationPopup.qml`, `jobaggregator.cpp`).
-/

namespace NotifyJobs

/-! ## NJ1: a job's state is a record overwritten field by field

`JobPrivate::update(QVariantMap)` and the V2 setters each overwrite the
fields they name and keep the rest. Model: a state maps each key to a
value; an update maps a key to `some v` (overwrite) or `none` (keep).

Program: `jobs.rs` `Update::merge` and `Job::apply`. Decision: the server
keeps one state per job and applies calls in order with no history; a burst
of calls can be merged into one message without changing what is shown. -/

def apply {K V : Type} (u : K → Option V) (s : K → V) : K → V :=
  fun k => match u k with
    | some v => v
    | none => s k

/-- Right-biased merge: the later update wins where both name a key. -/
def merge {K V : Type} (u₁ u₂ : K → Option V) : K → Option V :=
  fun k => match u₂ k with
    | some v => some v
    | none => u₁ k

theorem apply_merge {K V : Type} (u₁ u₂ : K → Option V) (s : K → V) :
    apply u₂ (apply u₁ s) = apply (merge u₁ u₂) s := by
  funext k
  unfold apply merge
  cases h₂ : u₂ k <;> cases h₁ : u₁ k <;> simp

theorem apply_idem {K V : Type} (u : K → Option V) (s : K → V) :
    apply u (apply u s) = apply u s := by
  funext k
  unfold apply
  cases h : u k <;> simp

/-- Merging is associative, so any grouping of a burst gives one update. -/
theorem merge_assoc {K V : Type} (a b c : K → Option V) :
    merge (merge a b) c = merge a (merge b c) := by
  funext k
  unfold merge
  cases hc : c k <;> cases hb : b k <;> simp

/-! ## NJ3: the tray ring

`JobAggregator::update`: the percentage is the integer mean of the running
jobs' percentages. Program: `mod.rs` `ring()`, with each percentage clamped
to 100 first (`setPercent(u)` accepts any `u32`). -/

def sum : List Nat → Nat
  | [] => 0
  | x :: xs => x + sum xs

theorem sum_le (xs : List Nat) (h : ∀ x ∈ xs, x ≤ 100) : sum xs ≤ 100 * xs.length := by
  induction xs with
  | nil => simp [sum]
  | cons x xs ih =>
    have hx : x ≤ 100 := h x (List.Mem.head _)
    have hr := ih (fun y hy => h y (List.Mem.tail _ hy))
    simp only [sum, List.length_cons]
    omega

theorem mean_le_100 (xs : List Nat) (h : ∀ x ∈ xs, x ≤ 100) :
    sum xs / xs.length ≤ 100 := by
  have := sum_le xs h
  exact Nat.div_le_of_le_mul (by rw [Nat.mul_comm]; exact this)

/-- Clamping keeps the mean in range whatever the applications send. -/
theorem clamped_mean_le_100 (xs : List Nat) :
    sum (xs.map (fun x => min x 100)) / xs.length ≤ 100 := by
  have h := mean_le_100 (xs.map (fun x => min x 100))
    (by intro y hy; simp only [List.mem_map] at hy; obtain ⟨x, _, rfl⟩ := hy; omega)
  simpa using h

/-! ## NJ4: which notifications pop up and which stay in history

`NotificationFilterProxyModel::filterAcceptsRow` with the popup model's
settings from `Globals.qml` and the history model's from `main.qml`.
`Settings::Private::groupBehavior` sets ShowPopupsInDnd only when
ShowPopups is set. Program: `policy.rs` `popup` and `history`. -/

inductive Urgency | low | normal | critical
  deriving DecidableEq

structure Behavior where
  showPopups : Bool
  popupsInDndRaw : Bool
  showInHistory : Bool

/-- `groupBehavior`: "show popups in dnd mode implies the show popups". -/
def Behavior.popupsInDnd (b : Behavior) : Bool := b.showPopups && b.popupsInDndRaw

structure Global where
  lowPriorityPopups : Bool
  criticalInDnd : Bool
  lowPriorityHistory : Bool

/-- The popup model's urgency set (`Globals.qml` `urgencies`). -/
def popupUrgency (g : Global) (dnd : Bool) : Urgency → Bool
  | .critical => !dnd || g.criticalInDnd
  | .normal => !dnd
  | .low => !dnd && g.lowPriorityPopups

/-- The popup filter: blacklist, then the DND whitelist, then urgency.
(`userActionFeedback` notifications are left out: Caelum sends none.) -/
def popup (g : Global) (b : Behavior) (dnd : Bool) (u : Urgency) : Bool :=
  if !b.showPopups then false
  else if dnd && b.popupsInDnd then true
  else popupUrgency g dnd u

/-- The history filter; `quiet` = added during DND without a popup
(`ignoreBlacklistDuringInhibition`). -/
def history (g : Global) (b : Behavior) (quiet : Bool) (u : Urgency) : Bool :=
  if quiet then true
  else if !b.showInHistory then false
  else match u with
    | .low => g.lowPriorityHistory
    | _ => true

theorem blacklist_wins (g : Global) (b : Behavior) (dnd : Bool) (u : Urgency)
    (h : b.showPopups = false) : popup g b dnd u = false := by
  simp [popup, h]

/-- A stale `ShowPopupsInDndMode=true` under `ShowPopups=false` never leaks. -/
theorem stale_whitelist_harmless (g : Global) (u : Urgency) :
    popup g ⟨false, true, true⟩ true u = false := by
  simp [popup]

theorem popup_outside_dnd (g : Global) (b : Behavior) (u : Urgency)
    (h : b.showPopups = true) :
    popup g b false u = (u ≠ .low || g.lowPriorityPopups) := by
  cases u <;> simp [popup, popupUrgency, h]

theorem popup_in_dnd (g : Global) (b : Behavior) (u : Urgency)
    (h : b.showPopups = true) :
    popup g b true u = (b.popupsInDndRaw || (u = .critical && g.criticalInDnd)) := by
  cases u <;> cases hp : b.popupsInDndRaw <;>
    simp [popup, popupUrgency, Behavior.popupsInDnd, h, hp]

theorem history_dnd_keeps (g : Global) (b : Behavior) (u : Urgency) :
    history g b true u = true := by
  simp [history]

theorem history_normal (g : Global) (b : Behavior) (h : b.showInHistory = true) :
    history g b false .normal = true ∧ history g b false .critical = true ∧
    history g b false .low = g.lowPriorityHistory := by
  simp [history, h]

/-- The user's effective `@other` rule (`/etc/xdg/plasmanotifyrc`):
`notify-send` without a desktop entry pops up but stays out of history. -/
theorem other_pops_but_no_history (g : Global) :
    popup g ⟨true, false, false⟩ false .normal = true ∧
    history g ⟨true, false, false⟩ false .normal = false := by
  simp [popup, popupUrgency, history]

/-! ## NJ5: grouping in the history

`NotificationGroupCollapsingProxyModel::filterAcceptsRow`: in a group of
`m` children (index `i`, newest at `m - 1` once sorted by date), a child is
shown iff it is among the newest `limit`, or unread since the history was
last opened (`expandUnread`), or a running job. Program: `mod.rs`
`grouped()`. -/

structure Child where
  unread : Bool
  running : Bool

def shown (limit m i : Nat) (c : Child) : Bool :=
  decide (m - limit ≤ i) || c.unread || c.running

theorem running_always_shown (limit m i : Nat) (c : Child) (h : c.running = true) :
    shown limit m i c = true := by
  simp [shown, h]

theorem newest_shown (limit m i : Nat) (c : Child) (h : m - limit ≤ i) :
    shown limit m i c = true := by
  simp [shown, h]

/-- A group of at most `limit` children hides nothing, so it needs no
"Show N More" expander. -/
theorem small_group_whole (limit m i : Nat) (c : Child) (h : m ≤ limit) :
    shown limit m i c = true := by
  have : m - limit = 0 := by omega
  simp [shown, this]

/-! ## NJ6: popup timeouts for jobs

`JobsModel::data(TimeoutRole)`: a stopped job without error → -1 (the
default timeout), otherwise 0 (persistent). `NotificationPopup.qml`
`effectiveTimeout`: -1 → default; else `dismissTimeout` if set; else the
model timeout. `Globals.qml`: `dismissTimeout` = default for a running job
when PermanentPopups is off, else 0. A timeout of 0 never expires.
Program: `mod.rs` `job_timeout`. -/

inductive JobState | running | suspended | stopped
  deriving DecidableEq

def modelTimeout (s : JobState) (error : Bool) : Int :=
  if s = .stopped && !error then -1 else 0

def dismissTimeout (s : JobState) (permanent : Bool) (dflt : Int) : Int :=
  if !permanent && s ≠ .stopped then dflt else 0

def effective (model dismiss dflt : Int) : Int :=
  if model = -1 then dflt else if dismiss ≠ 0 then dismiss else model

def jobTimeout (s : JobState) (error permanent : Bool) (dflt : Int) : Int :=
  effective (modelTimeout s error) (dismissTimeout s permanent dflt) dflt

theorem permanent_running_never_expires (dflt : Int) (s : JobState) (e : Bool)
    (h : s ≠ .stopped) : jobTimeout s e true dflt = 0 := by
  cases s <;> simp_all [jobTimeout, effective, modelTimeout, dismissTimeout]

theorem failed_never_expires (dflt : Int) (p : Bool) :
    jobTimeout .stopped true p dflt = 0 := by
  cases p <;> simp [jobTimeout, effective, modelTimeout, dismissTimeout]

theorem finished_uses_default (dflt : Int) (p : Bool) :
    jobTimeout .stopped false p dflt = dflt := by
  cases p <;> simp [jobTimeout, effective, modelTimeout]

theorem transient_running_uses_default (dflt : Int) (s : JobState) (e : Bool)
    (h : s ≠ .stopped) (hd : dflt ≠ 0) : jobTimeout s e false dflt = dflt := by
  cases s <;> simp_all [jobTimeout, effective, modelTimeout, dismissTimeout]

/-! ## NJ9: mirrored screens

`MirroredScreensTracker::checkScreensMirrored`: mirrored iff some pair of
distinct screens has one geometry containing the other. Containment of
rectangles is checked per axis; this is the interval form used by
`policy.rs` `mirrored`. -/

structure Rect where
  x : Int
  y : Int
  w : Int
  h : Int

def contains (a b : Rect) : Bool :=
  decide (a.x ≤ b.x) && decide (b.x + b.w ≤ a.x + a.w) &&
  decide (a.y ≤ b.y) && decide (b.y + b.h ≤ a.y + a.h)

theorem contains_refl (a : Rect) : contains a a = true := by
  simp [contains]

/-- Two side-by-side outputs (the user's layout) are not mirrored. -/
theorem side_by_side_not_mirrored :
    contains ⟨0, 0, 2560, 1440⟩ ⟨2560, 0, 1920, 1080⟩ = false ∧
    contains ⟨2560, 0, 1920, 1080⟩ ⟨0, 0, 2560, 1440⟩ = false := by
  decide

/-! ## NJ10: no call to a name of the shell is lost

zbus's object server takes incoming calls from a stream that a task of its
own subscribes, spawned on first use; the shell's bus thread runs that task
when it ticks the connection's executor. A call that reaches the
connection before the subscription matches no stream and is dropped,
unanswered. Model: `sub` is when the dispatcher subscribed (`none`: not
yet), and a call arriving at `t` is answered iff it subscribed by then. A
call to a well-known name reaches the shell only after the name is owned
(before that the bus refuses it), so it arrives at some `t ≥ own`.
`bus.rs` `answer_calls` pings the connection's own unique name, sending
again until a ping is answered, before the connection is handed to anyone;
so every name is requested, and owned, after an answered ping. -/

def answered (sub : Option Nat) (t : Nat) : Bool :=
  match sub with
  | some s => decide (s ≤ t)
  | none => false

/-- The subscription stays: once answered, a later call is answered too. -/
theorem answered_mono (sub : Option Nat) (t t' : Nat)
    (h : answered sub t = true) (ht : t ≤ t') : answered sub t' = true := by
  cases sub with
  | none => simp [answered] at h
  | some s => simp [answered] at h ⊢; omega

/-- The failure seen under load: the name owned at 0, the dispatcher
subscribed at 1, a caller's first call at 0 is never answered. -/
theorem first_call_lost : answered (some 1) 0 = false := by decide

/-- An answered ping arriving at `pa` shows the dispatcher had subscribed
by `pa`; a name owned after that answers every call that can reach it. -/
theorem names_after_ping_answer (sub : Option Nat) (pa own t : Nat)
    (ping : answered sub pa = true) (after : pa ≤ own) (reach : own ≤ t) :
    answered sub t = true :=
  answered_mono sub pa t ping (Nat.le_trans after reach)

/-- The retry ends: once the dispatcher has subscribed (at `s`), the first
ping sent at or after `s` is answered, since it arrives no earlier than it
was sent. -/
theorem ping_after_subscription_answered (s p arrive : Nat)
    (sent : s ≤ p) (travel : p ≤ arrive) : answered (some s) arrive = true := by
  simp [answered]; omega

end NotifyJobs
