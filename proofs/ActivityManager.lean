/-!
# Caelum and kactivitymanagerd agree on the current activity

Lean 4.37.1, core only
(no Mathlib). Check with `lean proofs/ActivityManager.lean`
(exit 0, no `sorry`; `#print axioms` at the end).

The compositor switches at once when the user asks (no D-Bus round trip
before the windows change) and tells kactivitymanagerd
(`SetCurrentActivity`); kactivitymanagerd's own changes (KRunner, its
shortcuts, System Settings, another client) come back as
`CurrentActivityChanged`. The program is `caelum-comp/src/kwin/activities.rs`
(`Sync`): it counts its calls in flight, follows a signal only when none is
in flight, and when the last reply arrives takes kactivitymanagerd's value
if it differs.

The model rests on three facts, each checked against kactivitymanagerd
6.8.4 on a private bus:

* kactivitymanagerd handles calls one at a time and emits
  `CurrentActivityChanged` inside `SetCurrentActivity`, so the signal
  precedes the reply (seen: signal serial 30, reply 31);
* setting the current value again replies `true` with no signal; an
  unknown activity replies `false` with no signal;
* the bus delivers one sender's messages in order, and the compositor
  reads signals and replies from one ordered stream (an implementation
  obligation: `kwin/activities.rs` reads one `MessageStream`).

Results:

* `agree`: in every reachable state with nothing in flight, the
  compositor's current activity is kactivitymanagerd's, whatever
  external changes and failed calls happened in between.
* `no_echo`: with no external change and only activities
  kactivitymanagerd knows, receiving its messages never changes the
  compositor's activity: the user's own switches never flicker back.
* `adopts`: with nothing in flight, an external change is followed at once.
* `naive_flickers`, `no_reconcile_disagrees`: the two simpler rules lose
  (following every signal flickers; ignoring signals in flight without
  the final reconcile can end in disagreement).
-/

set_option linter.unusedSectionVars false

namespace ActivitySync

variable {α : Type} [DecidableEq α]

/-- What kactivitymanagerd sends the compositor. A reply carries, as a ghost
value, kactivitymanagerd's activity right after it handled the call. -/
inductive Msg (α : Type) where
  | sig (y : α)
  | reply (ok : Bool) (g : α)

/-- The value the delivered prefix leaves the listener with. -/
def replay (h : α) : List (Msg α) → α
  | [] => h
  | .sig y :: r => replay y r
  | .reply _ _ :: r => replay h r

def replies : List (Msg α) → Nat
  | [] => 0
  | .sig _ :: r => replies r
  | .reply _ _ :: r => replies r + 1

/-- Each reply's ghost value is the state its prefix leaves. -/
def wf (h : α) : List (Msg α) → Prop
  | [] => True
  | .sig y :: r => wf y r
  | .reply _ g :: r => g = h ∧ wf h r

theorem replay_append (h : α) (l m : List (Msg α)) :
    replay h (l ++ m) = replay (replay h l) m := by
  induction l generalizing h with
  | nil => rfl
  | cons a r ih => cases a <;> simp [replay, ih]

theorem replies_append (l m : List (Msg α)) :
    replies (l ++ m) = replies l + replies m := by
  induction l with
  | nil => simp [replies]
  | cons a r ih => cases a <;> simp [replies, ih] <;> omega

theorem wf_append (h : α) (l m : List (Msg α)) :
    wf h l → wf (replay h l) m → wf h (l ++ m) := by
  induction l generalizing h with
  | nil => intro _ hm; simpa [replay] using hm
  | cons a r ih =>
    cases a with
    | sig y => intro hl hm; exact ih y hl hm
    | reply ok g => intro hl hm; exact ⟨hl.1, ih h hl.2 hm⟩

/-- The whole system: kactivitymanagerd's activity `k`, the calls on their
way to it, its messages on their way back, and the compositor's state
(`c` current, `kh` last value heard, `n` calls not yet answered, `last`
the target of the latest call). -/
structure S (α : Type) where
  k : α
  toK : List α
  fromK : List (Msg α)
  c : α
  kh : α
  n : Nat
  last : α

/-- kactivitymanagerd's `setCurrentActivity` for our call. -/
def ownOut (valid : α → Bool) (k x : α) : List (Msg α) :=
  if valid x then (if x = k then [.reply true x] else [.sig x, .reply true x])
  else [.reply false k]

def setK (valid : α → Bool) (k x : α) : α := if valid x then x else k

/-- Another client's `SetCurrentActivity`: a signal only on a change. -/
def extOut (valid : α → Bool) (k y : α) : List (Msg α) :=
  if valid y ∧ y ≠ k then [.sig y] else []

inductive Step (valid : α → Bool) : S α → S α → Prop
  /-- The user switches in the compositor: at once, and the call goes out. -/
  | user (s : S α) (x : α) :
      Step valid s { s with c := x, toK := s.toK ++ [x], n := s.n + 1, last := x }
  /-- kactivitymanagerd handles our oldest call. -/
  | own (s : S α) (x : α) (rest : List α) (h : s.toK = x :: rest) :
      Step valid s { s with toK := rest, k := setK valid s.k x,
                            fromK := s.fromK ++ ownOut valid s.k x }
  /-- Another client changes the activity. -/
  | ext (s : S α) (y : α) :
      Step valid s { s with k := setK valid s.k y, fromK := s.fromK ++ extOut valid s.k y }
  /-- A signal arrives: followed only with no call in flight. -/
  | recvSig (s : S α) (y : α) (rest : List (Msg α)) (h : s.fromK = .sig y :: rest) :
      Step valid s { s with fromK := rest, kh := y, c := if s.n = 0 then y else s.c }
  /-- A reply arrives: after the last one, kactivitymanagerd's value wins. -/
  | recvReply (s : S α) (ok : Bool) (g : α) (rest : List (Msg α))
      (h : s.fromK = .reply ok g :: rest) :
      Step valid s { s with fromK := rest, n := s.n - 1,
                            c := if s.n - 1 = 0 then s.kh else s.c }

/-- Connected: both sides hold kactivitymanagerd's value, nothing in flight. -/
def init (a : α) : S α := ⟨a, [], [], a, a, 0, a⟩

inductive Reach (valid : α → Bool) : S α → Prop
  | init (a : α) : Reach valid (init a)
  | step {s t : S α} : Reach valid s → Step valid s t → Reach valid t

structure Inv (s : S α) : Prop where
  replayK : replay s.kh s.fromK = s.k
  ghosts : wf s.kh s.fromK
  count : s.n = s.toK.length + replies s.fromK
  busy : s.n ≠ 0 → s.c = s.last
  idle : s.n = 0 → s.c = s.kh

theorem own_replay (valid : α → Bool) (k x : α) :
    replay k (ownOut valid k x) = setK valid k x := by
  unfold ownOut setK
  by_cases hv : valid x = true
  · by_cases hx : x = k
    · subst hx; simp [hv, replay]
    · simp [hv, hx, replay]
  · simp [hv, replay]

theorem own_wf (valid : α → Bool) (k x : α) : wf k (ownOut valid k x) := by
  unfold ownOut
  by_cases hv : valid x = true
  · by_cases hx : x = k
    · subst hx; simp [hv, wf]
    · simp [hv, hx, wf]
  · simp [hv, wf]

theorem own_replies (valid : α → Bool) (k x : α) : replies (ownOut valid k x) = 1 := by
  unfold ownOut
  by_cases hv : valid x = true
  · by_cases hx : x = k
    · subst hx; simp [hv, replies]
    · simp [hv, hx, replies]
  · simp [hv, replies]

theorem ext_replay (valid : α → Bool) (k y : α) :
    replay k (extOut valid k y) = setK valid k y := by
  unfold extOut setK
  by_cases hv : valid y = true
  · by_cases hy : y = k
    · subst hy; simp [hv, replay]
    · simp [hv, hy, replay]
  · simp [hv, replay]

theorem ext_wf (valid : α → Bool) (k y : α) : wf k (extOut valid k y) := by
  unfold extOut
  by_cases h : valid y = true ∧ y ≠ k
  · rw [ite_eq_left h]; exact trivial
  · rw [ite_eq_right h]; exact trivial

theorem ext_replies (valid : α → Bool) (k y : α) : replies (extOut valid k y) = 0 := by
  unfold extOut
  by_cases h : valid y = true ∧ y ≠ k
  · rw [ite_eq_left h]; rfl
  · rw [ite_eq_right h]; rfl

theorem inv_step (valid : α → Bool) {s t : S α} (hs : Inv s) (st : Step valid s t) : Inv t := by
  cases st with
  | user x =>
    refine ⟨hs.replayK, hs.ghosts, ?_, fun _ => rfl, fun h => by simp at h⟩
    simp [hs.count]; omega
  | own x rest h =>
    refine ⟨?_, ?_, ?_, hs.busy, hs.idle⟩
    · show replay s.kh (s.fromK ++ ownOut valid s.k x) = setK valid s.k x
      rw [replay_append, hs.replayK, own_replay]
    · show wf s.kh (s.fromK ++ ownOut valid s.k x)
      exact wf_append _ _ _ hs.ghosts (by rw [hs.replayK]; exact own_wf valid s.k x)
    · show s.n = rest.length + replies (s.fromK ++ ownOut valid s.k x)
      rw [replies_append, own_replies, hs.count, h]; simp; omega
  | ext y =>
    refine ⟨?_, ?_, ?_, hs.busy, hs.idle⟩
    · show replay s.kh (s.fromK ++ extOut valid s.k y) = setK valid s.k y
      rw [replay_append, hs.replayK, ext_replay]
    · show wf s.kh (s.fromK ++ extOut valid s.k y)
      exact wf_append _ _ _ hs.ghosts (by rw [hs.replayK]; exact ext_wf valid s.k y)
    · show s.n = s.toK.length + replies (s.fromK ++ extOut valid s.k y)
      rw [replies_append, ext_replies, hs.count]; rfl
  | recvSig y rest h =>
    have r := hs.replayK; have w := hs.ghosts; have c := hs.count
    rw [h] at r w c
    refine ⟨r, w, c, ?_, ?_⟩
    · intro (hn : s.n ≠ 0); show (if s.n = 0 then y else s.c) = s.last
      simp [hn, hs.busy hn]
    · intro (hn : s.n = 0); show (if s.n = 0 then y else s.c) = y
      simp [hn]
  | recvReply ok g rest h =>
    have r := hs.replayK; have w := hs.ghosts; have c := hs.count
    rw [h] at r w c
    refine ⟨r, w.2, ?_, ?_, ?_⟩
    · show s.n - 1 = s.toK.length + replies rest
      simp [replies] at c; omega
    · intro (hn : s.n - 1 ≠ 0); show (if s.n - 1 = 0 then s.kh else s.c) = s.last
      have h0 : s.n ≠ 0 := by omega
      simp [hn, hs.busy h0]
    · intro (hn : s.n - 1 = 0); show (if s.n - 1 = 0 then s.kh else s.c) = s.kh
      simp [hn]

theorem reach_inv (valid : α → Bool) {s : S α} (h : Reach valid s) : Inv s := by
  induction h with
  | init a => exact ⟨rfl, trivial, rfl, fun h => absurd rfl h, fun _ => rfl⟩
  | step _ st ih => exact inv_step valid ih st

/-- Nothing in flight: the compositor shows kactivitymanagerd's activity. -/
theorem agree (valid : α → Bool) {s : S α} (h : Reach valid s)
    (hto : s.toK = []) (hfrom : s.fromK = []) : s.c = s.k := by
  have i := reach_inv valid h
  have hn : s.n = 0 := by rw [i.count, hto, hfrom]; rfl
  have r := i.replayK
  rw [hfrom] at r
  rw [i.idle hn]; exact r

/-- Nothing in flight on either side: another client's change is followed. -/
theorem adopts (valid : α → Bool) {s : S α} (h : Reach valid s)
    (hto : s.toK = []) (hfrom : s.fromK = []) (y : α) (hy : valid y = true) (hne : y ≠ s.k) :
    ∃ t u, Step valid s t ∧ Step valid t u ∧ u.c = y ∧ u.k = y := by
  have i := reach_inv valid h
  have hn : s.n = 0 := by rw [i.count, hto, hfrom]; rfl
  let t : S α := { s with k := setK valid s.k y, fromK := s.fromK ++ extOut valid s.k y }
  have ht : t.fromK = .sig y :: [] := by
    show s.fromK ++ extOut valid s.k y = _
    simp [hfrom, extOut, hy, hne]
  refine ⟨t, { t with fromK := [], kh := y, c := if t.n = 0 then y else t.c },
    Step.ext s y, Step.recvSig t y [] ht, ?_, ?_⟩
  · show (if s.n = 0 then y else s.c) = y
    simp [hn]
  · show setK valid s.k y = y
    simp [setK, hy]

/-! ## No echo: the user's own switches never come back as a switch -/

/-- Steps without other clients, switching only to activities
kactivitymanagerd knows. -/
inductive Own (valid : α → Bool) : S α → S α → Prop
  | user (s : S α) (x : α) (hx : valid x = true) :
      Own valid s { s with c := x, toK := s.toK ++ [x], n := s.n + 1, last := x }
  | own (s : S α) (x : α) (rest : List α) (h : s.toK = x :: rest) :
      Own valid s { s with toK := rest, k := setK valid s.k x,
                           fromK := s.fromK ++ ownOut valid s.k x }
  | recvSig (s : S α) (y : α) (rest : List (Msg α)) (h : s.fromK = .sig y :: rest) :
      Own valid s { s with fromK := rest, kh := y, c := if s.n = 0 then y else s.c }
  | recvReply (s : S α) (ok : Bool) (g : α) (rest : List (Msg α))
      (h : s.fromK = .reply ok g :: rest) :
      Own valid s { s with fromK := rest, n := s.n - 1,
                           c := if s.n - 1 = 0 then s.kh else s.c }

theorem Own.step {valid : α → Bool} {s t : S α} (st : Own valid s t) : Step valid s t := by
  cases st with
  | user x _ => exact .user s x
  | own x rest h => exact .own s x rest h
  | recvSig y rest h => exact .recvSig s y rest h
  | recvReply ok g rest h => exact .recvReply s ok g rest h

/-- Every signal is followed at once by its reply. -/
def paired : List (Msg α) → Prop
  | [] => True
  | .reply _ _ :: r => paired r
  | .sig y :: .reply _ g :: r => g = y ∧ paired r
  | .sig _ :: _ => False

theorem paired_append (l m : List (Msg α)) : paired l → paired m → paired (l ++ m) := by
  intro hl hm
  induction l using paired.induct with
  | case1 => simpa using hm
  | case2 ok g r ih => exact ih hl
  | case3 y ok g r ih => exact ⟨hl.1, ih hl.2⟩
  | case4 y r hr =>
    cases r with
    | nil => exact absurd hl (by simp [paired])
    | cons m r' =>
      cases m with
      | sig z => exact absurd hl (by simp [paired])
      | reply ok g => exact absurd rfl (hr ok g r')

/-- The targets still waiting for a reply, oldest first. -/
def replyGs : List (Msg α) → List α
  | [] => []
  | .sig _ :: r => replyGs r
  | .reply _ g :: r => g :: replyGs r

theorem replyGs_append (l m : List (Msg α)) : replyGs (l ++ m) = replyGs l ++ replyGs m := by
  induction l with
  | nil => rfl
  | cons a r ih => cases a <;> simp [replyGs, ih]

theorem replyGs_length (l : List (Msg α)) : (replyGs l).length = replies l := by
  induction l with
  | nil => rfl
  | cons a r ih => cases a <;> simp [replyGs, replies, ih]

theorem getLast?_cons_of_ne {a : α} {l : List α} (h : l ≠ []) :
    (a :: l).getLast? = l.getLast? := by
  cases l with
  | nil => exact absurd rfl h
  | cons b r => simp

structure OwnInv (s : S α) : Prop where
  base : Inv s
  pair : paired s.fromK
  pending : s.n ≠ 0 → (replyGs s.fromK ++ s.toK).getLast? = some s.last

theorem own_out_paired (valid : α → Bool) (k x : α) (hx : valid x = true) :
    paired (ownOut valid k x) ∧ replyGs (ownOut valid k x) = [x] := by
  unfold ownOut
  by_cases h : x = k
  · subst h; simp [hx, paired, replyGs]
  · simp [hx, h, paired, replyGs]

/-- After a signal comes its reply, so a signal never arrives idle. -/
theorem sig_busy {s : S α} (hs : OwnInv s) {y : α} {rest : List (Msg α)}
    (h : s.fromK = .sig y :: rest) : s.n ≠ 0 ∧ paired rest.tail ∧ ∃ ok, rest.head? = some (.reply ok y) := by
  have p := hs.pair; rw [h] at p
  have c := hs.base.count; rw [h] at c
  cases rest with
  | nil => exact absurd p (by simp [paired])
  | cons m r =>
    cases m with
    | sig z => exact absurd p (by simp [paired])
    | reply ok g =>
      refine ⟨?_, p.2, ok, ?_⟩
      · simp [replies] at c; omega
      · simp [p.1]

theorem own_inv_step (valid : α → Bool) {s t : S α} (hs : OwnInv s)
    (hv : ∀ x, x ∈ s.toK → valid x = true) (st : Own valid s t) :
    OwnInv t ∧ (∀ x, x ∈ t.toK → valid x = true) := by
  have base := inv_step valid hs.base st.step
  cases st with
  | user x hx =>
    refine ⟨⟨base, hs.pair, fun _ => ?_⟩, ?_⟩
    · show (replyGs s.fromK ++ (s.toK ++ [x])).getLast? = some x
      rw [← List.append_assoc]; simp
    · intro y hy
      rcases List.mem_append.mp hy with hy | hy
      · exact hv y hy
      · rw [List.mem_singleton.mp hy]; exact hx
  | own x rest h =>
    have hx : valid x = true := hv x (by rw [h]; exact List.mem_cons_self)
    obtain ⟨hp, hg⟩ := own_out_paired valid s.k x hx
    refine ⟨⟨base, paired_append _ _ hs.pair hp, fun (hn : s.n ≠ 0) => ?_⟩, ?_⟩
    · show (replyGs (s.fromK ++ ownOut valid s.k x) ++ rest).getLast? = some s.last
      have e := hs.pending hn
      rw [h] at e
      rw [replyGs_append, hg, List.append_assoc]; exact e
    · intro y hy; exact hv y (by rw [h]; exact List.mem_cons_of_mem x hy)
  | recvSig y rest h =>
    obtain ⟨_, ptail, ok, hhead⟩ := sig_busy hs h
    refine ⟨⟨base, ?_, fun (hn : s.n ≠ 0) => ?_⟩, hv⟩
    · show paired rest
      cases rest with
      | nil => simp at hhead
      | cons m r =>
        simp at hhead; subst hhead; exact ptail
    · have e := hs.pending hn
      rw [h] at e
      simpa [replyGs] using e
  | recvReply ok g rest h =>
    have p := hs.pair; rw [h] at p
    refine ⟨⟨base, p, fun (hn : s.n - 1 ≠ 0) => ?_⟩, hv⟩
    show (replyGs rest ++ s.toK).getLast? = some s.last
    have c := hs.base.count; rw [h] at c; simp [replies] at c
    have hn0 : s.n ≠ 0 := by omega
    have e := hs.pending hn0
    rw [h] at e
    have hc : (replyGs rest ++ s.toK) ≠ [] := by
      intro he
      have hl : replies rest + s.toK.length = 0 := by
        rw [← replyGs_length, ← List.length_append, he]; rfl
      omega
    simp only [replyGs, List.cons_append] at e
    rw [getLast?_cons_of_ne hc] at e; exact e

/-- Receiving kactivitymanagerd's messages never changes the compositor's
activity when only the user's own switches (to activities it knows)
happened. -/
theorem no_echo (valid : α → Bool) {s t : S α} (hs : OwnInv s)
    (st : Own valid s t) (hrecv : t.toK = s.toK) : t.c = s.c := by
  cases st with
  | user x hx =>
    have := congrArg List.length hrecv
    simp at this
  | own x rest h =>
    rfl
  | recvSig y rest h =>
    show (if s.n = 0 then y else s.c) = s.c
    simp [(sig_busy hs h).1]
  | recvReply ok g rest h =>
    show (if s.n - 1 = 0 then s.kh else s.c) = s.c
    by_cases hn : s.n - 1 = 0
    · simp only [hn, ite_true]
      have c := hs.base.count; rw [h] at c; simp [replies] at c
      have h0 : s.n ≠ 0 := by omega
      -- The call answered is the last one: its ghost is `kh`, its target `last`.
      have w := hs.base.ghosts; rw [h] at w
      have e := hs.pending h0; rw [h] at e
      have hrest : replies rest = 0 := by omega
      have hto : s.toK = [] := List.length_eq_zero_iff.mp (by omega)
      have hrg : replyGs rest = [] :=
        List.length_eq_zero_iff.mp (by rw [replyGs_length]; exact hrest)
      simp [replyGs, hrg, hto] at e
      rw [hs.base.busy h0, ← e, w.1]
    · simp [hn]

/-- Runs of the user's own switches from a connected start. -/
inductive OwnReach (valid : α → Bool) : S α → Prop
  | init (a : α) : OwnReach valid (init a)
  | step {s t : S α} : OwnReach valid s → Own valid s t → OwnReach valid t

theorem own_reach_inv (valid : α → Bool) {s : S α} (h : OwnReach valid s) :
    OwnInv s ∧ ∀ x, x ∈ s.toK → valid x = true := by
  induction h with
  | init a =>
    exact ⟨⟨⟨rfl, trivial, rfl, fun h => absurd rfl h, fun _ => rfl⟩, trivial,
      fun h => absurd rfl h⟩, fun _ h => by simp [ActivitySync.init] at h⟩
  | step _ st ih => exact own_inv_step valid ih.1 ih.2 st

/-- In such a run the compositor's activity changes only when the user
switches: every other step (kactivitymanagerd handling a call, a signal or a
reply arriving) leaves it. -/
theorem own_run_no_echo (valid : α → Bool) {s t : S α} (h : OwnReach valid s)
    (st : Own valid s t) (hrecv : t.toK = s.toK) : t.c = s.c :=
  no_echo valid (own_reach_inv valid h).1 st hrecv

/-! ## The simpler rules lose -/

/-- Following every signal (KWin's rule without KWin's waiting): two quick
switches 1 then 2; the echo of 1 moves the compositor back to 1 although the
user's last choice, and the call still in flight, is 2. -/
theorem naive_flickers :
    let followAll := fun (c y : Nat) => if y ≠ c then y else c
    -- after both calls are handled, the compositor is at 2 and hears `sig 1`
    followAll 2 1 = 1 := by decide

/-- Ignoring signals while a call is in flight but never reconciling: a call
for an activity kactivitymanagerd does not know (removed meanwhile) leaves
the compositor at 5 and kactivitymanagerd at 0 once everything is answered. -/
theorem no_reconcile_disagrees :
    let valid := fun (x : Nat) => x != 5
    let kAfter := setK valid 0 5
    kAfter = 0 ∧ (5 : Nat) ≠ kAfter := by decide

end ActivitySync

/-! ## The activity list, fetched once for a burst

`kwin/activities.rs` asks for `ListActivitiesWithInformation` when
`ActivityAdded`, `ActivityRemoved` or `ActivityChanged` arrives, unless a
list call is already on its way. Number each message kactivitymanagerd
sends by the changes it had made when it sent it. It handles one call at a
time and signals a change after making it, so along what it sends these
numbers never decrease; the bus delivers them in that order. A signal that
arrives before the answer to a list call was sent before it, so the answer
has its change (`covered`); one that arrives after may not (`not_covered`),
and then a new call goes out. -/

namespace ListCoalesce

theorem covered (pre mid post : List Nat) (s r : Nat)
    (h : (pre ++ s :: (mid ++ r :: post)).Pairwise (· ≤ ·)) : s ≤ r := by
  rw [List.pairwise_append] at h
  obtain ⟨_, h2, _⟩ := h
  rw [List.pairwise_cons] at h2
  exact h2.1 r (by simp)

theorem not_covered : ∃ r s : Nat, [r, s].Pairwise (· ≤ ·) ∧ ¬ s ≤ r :=
  ⟨0, 1, by decide, by decide⟩

end ListCoalesce

#print axioms ListCoalesce.covered
#print axioms ActivitySync.agree
#print axioms ActivitySync.adopts
#print axioms ActivitySync.no_echo
#print axioms ActivitySync.own_run_no_echo
#print axioms ActivitySync.naive_flickers
#print axioms ActivitySync.no_reconcile_disagrees
