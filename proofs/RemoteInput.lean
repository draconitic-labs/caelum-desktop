/-
  Caelum: remote-desktop input (R1, R2, R5).

  Core Lean 4 only (no Mathlib). Check with
    lean proofs/RemoteInput.lean

  R2 models one key (or one pointer button): the rule is per key and keys
  are independent, so one key is the whole argument. A source's holdings
  are a list of source ids, one entry per press it holds; the program
  stores the same information as counts (per key: total, and per source).
  The total `n(k)` is the list's length, the source's hold `h_s(k)` is the
  number of entries equal to `s`.
-/

namespace RemoteInput

/-! ## R2. Merging sources onto one seat -/

inductive Ev where
  | press
  | release
  deriving DecidableEq, Repr

/-- The physical devices together (libinput, winit, virtual pointer, dwell). -/
def physical : Nat := 0

/-- One event from source `s` on holdings `l`: the new holdings and
    whether the seat receives the event.
    * press: the source holds one more; forwarded iff nobody held the key.
      A remote source is one logical keyboard: its press of a key it
      already holds changes nothing (Xwayland repeats Shift presses).
      The physical source counts, since two keyboards may hold one key.
    * matched release: one hold fewer; forwarded iff it was the last hold.
    * unmatched release (the source holds nothing): from the physical
      source it passes through as before, but only while nobody holds the
      key; from a remote source it is dropped. -/
def step (l : List Nat) (s : Nat) : Ev → List Nat × Bool
  | .press => if s != physical && s ∈ l then (l, false) else (s :: l, l.isEmpty)
  | .release =>
    if s ∈ l then (l.erase s, l.length == 1)
    else (l, s == physical && l.isEmpty)

/-- The seat's belief, updated only by forwarded events. A forwarded
    release on a released key leaves it released (idempotent). -/
def seatAfter (seat : Bool) (e : Ev) (fwd : Bool) : Bool :=
  if fwd then e == .press else seat

/-- A remote source pressing a key it holds: nothing changes. -/
theorem step_press_held {l : List Nat} {s : Nat}
    (hc : (s != physical && decide (s ∈ l)) = true) : step l s .press = (l, false) := by
  simp only [step, hc, ↓reduceIte]

theorem step_press_new {l : List Nat} {s : Nat}
    (hc : ¬(s != physical && decide (s ∈ l)) = true) :
    step l s .press = (s :: l, l.isEmpty) := by
  simp only [step, Bool.eq_false_iff.mpr hc, Bool.false_eq_true, ↓reduceIte]

theorem length_erase_mem {l : List Nat} {s : Nat} (h : s ∈ l) :
    (l.erase s).length = l.length - 1 := List.length_erase_of_mem h

/-- The forwarded events are exactly the changes of "somebody holds the
    key", except the physical pass-through release, which changes nothing
    and finds the key already released. -/
theorem step_forwards_iff_flip (l : List Nat) (s : Nat) (e : Ev) :
    let r := step l s e
    (r.2 = true ∧ e = .press → l.length = 0 ∧ r.1.length = 1) ∧
    (r.2 = true ∧ e = .release → r.1.length = 0) ∧
    (r.2 = false → (0 < l.length ↔ 0 < r.1.length)) := by
  cases e with
  | press =>
    by_cases hc : (s != physical && decide (s ∈ l)) = true
    · rw [step_press_held hc]
      refine ⟨?_, ?_, ?_⟩
      · intro ⟨h, _⟩; cases h
      · intro ⟨_, h⟩; cases h
      · intro _; exact Iff.rfl
    rw [step_press_new hc]
    refine ⟨?_, ?_, ?_⟩
    · intro ⟨h, _⟩
      cases l with
      | nil => simp
      | cons _ _ => simp at h
    · intro ⟨_, h⟩; cases h
    · intro h
      cases l with
      | nil => simp at h
      | cons _ _ => simp
  | release =>
    simp only [step]
    by_cases hm : s ∈ l
    · simp only [hm, ite_true]
      have hlen := length_erase_mem hm
      have hpos : 0 < l.length := List.length_pos_of_mem hm
      refine ⟨?_, ?_, ?_⟩
      · intro ⟨_, h⟩; cases h
      · intro ⟨h, _⟩
        have : l.length = 1 := by simpa using h
        omega
      · intro h
        have : l.length ≠ 1 := by simpa using h
        constructor
        · intro _; omega
        · intro _; exact hpos
    · simp only [hm, ite_false]
      refine ⟨?_, ?_, ?_⟩
      · intro ⟨_, h⟩; cases h
      · intro ⟨h, _⟩
        have : l.isEmpty = true := by
          simp only [Bool.and_eq_true] at h; exact h.2
        cases l with
        | nil => rfl
        | cons _ _ => simp at this
      · intro _; simp

/-- The seat's view stays equal to "somebody holds the key". So the seat
    never gets two presses or two releases in a row that matter, and a
    key is down at the seat iff some source holds it. -/
theorem seat_view_invariant (l : List Nat) (s : Nat) (e : Ev) (seat : Bool)
    (inv : seat = decide (0 < l.length)) :
    let r := step l s e
    seatAfter seat e r.2 = decide (0 < r.1.length) := by
  cases e with
  | press =>
    by_cases hc : (s != physical && decide (s ∈ l)) = true
    · simp only [step_press_held hc, seatAfter]; simp [inv]
    simp only [step_press_new hc, seatAfter]
    cases l with
    | nil => simp
    | cons x xs => simp [inv]
  | release =>
    simp only [step, seatAfter]
    by_cases hm : s ∈ l
    · simp only [hm, ite_true]
      have hlen := length_erase_mem hm
      have hpos : 0 < l.length := List.length_pos_of_mem hm
      by_cases h1 : l.length = 1
      · simp [h1, hlen]
      · have : (l.length == 1) = false := by simpa using h1
        rw [this]
        simp only [Bool.false_eq_true, ite_false, inv]
        have : 0 < l.length - 1 := by omega
        simp [hpos, hlen, this]
    · simp only [hm, ite_false]
      by_cases hp : (s == physical && l.isEmpty) = true
      · simp only [hp, ite_true]
        have : l.isEmpty = true := by
          simp only [Bool.and_eq_true] at hp; exact hp.2
        cases l with
        | nil => simp
        | cons _ _ => simp at this
      · have hf : (s == physical && l.isEmpty) = false := by simpa using hp
        simp [hf, inv]

/-- A forwarded press always finds the key released at the seat. -/
theorem no_double_press (l : List Nat) (s : Nat) (seat : Bool)
    (inv : seat = decide (0 < l.length)) (h : (step l s .press).2 = true) :
    seat = false := by
  by_cases hc : (s != physical && decide (s ∈ l)) = true
  · rw [step_press_held hc] at h; cases h
  rw [step_press_new hc] at h
  cases l with
  | nil => simp [inv]
  | cons _ _ => simp at h

/-- Runs events of one source from holdings `l`; the forwarded flags. -/
def run (s : Nat) : List Nat → List Ev → List Bool
  | _, [] => []
  | l, e :: es => let r := step l s e; r.2 :: run s r.1 es

/-- Strictly alternating press/release, starting with a press. -/
def alternating : List Ev → Bool
  | [] => true
  | [.press] => true
  | .press :: .release :: es => alternating es
  | _ => false

/-- One physical keyboard alone (libinput alternates per device): every
    event reaches the seat, so merging changes nothing for the user's
    own keyboard. -/
theorem single_source_identity (es : List Ev) (h : alternating es = true) :
    (run physical [] es).all id = true := by
  induction es using alternating.induct with
  | case1 => rfl
  | case2 => rfl
  | case3 es ih =>
    simp only [alternating] at h
    simpa [run, step, physical] using ih h
  | case4 es hnil hpr hpre =>
    cases es with
    | nil => exact absurd rfl hnil
    | cons e rest =>
      cases e with
      | release => simp [alternating] at h
      | press =>
        cases rest with
        | nil => exact absurd rfl hpr
        | cons e2 rest2 =>
          cases e2 with
          | press => simp [alternating] at h
          | release => exact absurd rfl (hpre rest2)

/-- Releases `s`'s holdings one by one through `step`. -/
def dropSource (s : Nat) : Nat → List Nat → List Nat × List Bool
  | 0, l => (l, [])
  | k + 1, l =>
    let r := step l s .release
    let rest := dropSource s k r.1
    (rest.1, r.2 :: rest.2)

theorem count_erase_self (l : List Nat) (s : Nat) :
    (l.erase s).count s = l.count s - 1 := by
  induction l with
  | nil => simp
  | cons x xs ih =>
    by_cases h : x = s
    · subst h; simp
    · have hne : (x == s) = false := by simpa using h
      simp only [List.erase_cons, hne, Bool.false_eq_true, ite_false, List.count_cons,
        ih]
      have : xs.count s ≥ 0 := Nat.zero_le _
      by_cases hc : xs.count s = 0 <;> simp [hc] <;> omega

theorem length_erase_count (l : List Nat) (s : Nat) (h : 0 < l.count s) :
    (l.erase s).length = l.length - 1 :=
  length_erase_mem (List.count_pos_iff.mp h)

/-- Dropping a source releases exactly what it held: afterwards it holds
    nothing, the other sources' holdings are untouched in number, and a
    release reaches the seat iff the total reaches zero, i.e. iff nobody
    else held the key. -/
theorem drop_source_clears (s : Nat) (l : List Nat) :
    let r := dropSource s (l.count s) l
    r.1.count s = 0 ∧ r.1.length = l.length - l.count s ∧
    (r.2.any id = true ↔ (0 < l.count s ∧ l.count s = l.length)) := by
  -- generalize the number of steps
  suffices H : ∀ k l, l.count s = k →
      (dropSource s k l).1.count s = 0 ∧
      (dropSource s k l).1.length = l.length - k ∧
      ((dropSource s k l).2.any id = true ↔ (0 < k ∧ k = l.length)) by
    exact H _ l rfl
  intro k
  induction k with
  | zero => intro l _; simp_all [dropSource]
  | succ k ih =>
    intro l hc
    have hpos : 0 < l.count s := by omega
    have hmem : s ∈ l := List.count_pos_iff.mp hpos
    have hlen := length_erase_mem hmem
    have hce : (l.erase s).count s = k := by rw [count_erase_self]; omega
    obtain ⟨h1, h2, h3⟩ := ih (l.erase s) hce
    have hle : l.count s ≤ l.length := List.count_le_length
    simp only [dropSource, step, hmem, ite_true]
    refine ⟨h1, ?_, ?_⟩
    · rw [h2, hlen]; omega
    · rw [hlen] at h3
      simp only [List.any_cons, id_eq, Bool.or_eq_true, beq_iff_eq]
      rw [h3]
      constructor
      · rintro (h | ⟨h, h'⟩) <;> omega
      · rintro ⟨_, h⟩
        by_cases hk : k = 0
        · left; omega
        · right; omega

/-! ## R5. Portal EIS connections die with their session -/

/-- `grants`: IPC connections holding a remote-desktop session;
    `expects`: (peer pid, grant) declared before a connect;
    `ctxs`: (EIS connection, grant). -/
structure Net where
  grants : List Nat
  expects : List (Nat × Nat)
  ctxs : List (Nat × Nat)

def Inv (n : Net) : Prop :=
  (∀ x ∈ n.ctxs, x.2 ∈ n.grants) ∧ (∀ x ∈ n.expects, x.2 ∈ n.grants)

/-- `EisExpect` on grant `g` from peer `pid`; refused without a grant. -/
def expect (n : Net) (g pid : Nat) : Net :=
  if g ∈ n.grants then { n with expects := (pid, g) :: n.expects } else n

/-- An EIS connection `c` from `pid`: accepted iff an expectation for that
    pid exists (it is consumed). -/
def accept (n : Net) (c pid : Nat) : Net × Bool :=
  match n.expects.find? (fun x => x.1 == pid) with
  | some x => ({ n with expects := n.expects.erase x, ctxs := (c, x.2) :: n.ctxs }, true)
  | none => (n, false)

/-- The grant's IPC connection closed (session closed, portal died). -/
def close (n : Net) (g : Nat) : Net :=
  { grants := n.grants.filter (· != g)
    expects := n.expects.filter (fun x => x.2 != g)
    ctxs := n.ctxs.filter (fun x => x.2 != g) }

theorem expect_inv (n : Net) (g pid : Nat) (h : Inv n) : Inv (expect n g pid) := by
  unfold expect
  by_cases hg : g ∈ n.grants
  · simp only [hg, ite_true]
    refine ⟨h.1, ?_⟩
    intro x hx
    simp only [List.mem_cons] at hx
    rcases hx with rfl | hx
    · exact hg
    · exact h.2 x hx
  · simp only [hg, ite_false]; exact h

/-- Every accepted connection belongs to a live grant, and accepting
    keeps the invariant. -/
theorem accepted_has_grant (n : Net) (c pid : Nat) (h : Inv n)
    (ha : (accept n c pid).2 = true) :
    Inv (accept n c pid).1 ∧ ∃ g, (c, g) ∈ (accept n c pid).1.ctxs ∧ g ∈ n.grants := by
  unfold accept at *
  cases hf : n.expects.find? (fun x => x.1 == pid) with
  | none => simp [hf] at ha
  | some x =>
    have hx : x ∈ n.expects := List.mem_of_find?_eq_some hf
    have hg : x.2 ∈ n.grants := h.2 x hx
    simp only []
    refine ⟨⟨?_, ?_⟩, x.2, List.mem_cons_self, hg⟩
    · intro y hy
      simp only [List.mem_cons] at hy
      rcases hy with rfl | hy
      · exact hg
      · exact h.1 y hy
    · intro y hy
      exact h.2 y (List.mem_of_mem_erase hy)

/-- Closing a grant leaves nothing tagged with it and keeps the invariant. -/
theorem close_kills_children (n : Net) (g : Nat) (h : Inv n) :
    Inv (close n g) ∧ (∀ x ∈ (close n g).ctxs, x.2 ≠ g) ∧
    (∀ x ∈ (close n g).expects, x.2 ≠ g) := by
  refine ⟨⟨?_, ?_⟩, ?_, ?_⟩
  · intro x hx
    simp only [close, List.mem_filter, bne_iff_ne, ne_eq] at hx ⊢
    exact ⟨h.1 x hx.1, hx.2⟩
  · intro x hx
    simp only [close, List.mem_filter, bne_iff_ne, ne_eq] at hx ⊢
    exact ⟨h.2 x hx.1, hx.2⟩
  · intro x hx
    simp only [close, List.mem_filter, bne_iff_ne, ne_eq] at hx
    exact hx.2
  · intro x hx
    simp only [close, List.mem_filter, bne_iff_ne, ne_eq] at hx
    exact hx.2

/-! ## R5. ConnectToEIS takes the right reply

caelum-comp answers every request on a connection with exactly one
`Reply`, in order. The portal counts the replies it still owes on a
session's connection (`Remote::unanswered` in `caelum-portal`), sends
`ExpectEis` and reads replies until the count reaches zero
(`rd_eis_socket`). Requests still unanswered are `q`; replies arrive as
`q ++ [e]`. The reply read when the count reaches zero is the last of
them, `ExpectEis`'s, whatever `q` holds (input replies, the grant's). -/

/-- Reads `k` replies off `rs`; the last one read. -/
def lastRead {α : Type} : Nat → List α → Option α → Option α
  | 0, _, last => last
  | _ + 1, [], last => last
  | k + 1, r :: rs, _ => lastRead k rs (some r)

theorem reply_after_owed {α : Type} (q : List α) (e : α) (last : Option α) :
    lastRead (q.length + 1) (q ++ [e]) last = some e := by
  induction q generalizing last with
  | nil => rfl
  | cons r rs ih =>
    show lastRead (rs.length + 1) (rs ++ [e]) (some r) = some e
    exact ih (some r)

/-! ## R1. An in-range absolute value never leaves the layout -/

/-- libinput's `absinfo_scale_axis`: `(v - min) * W / (max - min + 1)`. -/
theorem abs_in_box (v lo hi W : Nat) (h1 : lo ≤ v) (h2 : v ≤ hi) (hW : 0 < W) :
    (v - lo) * W / (hi - lo + 1) < W := by
  have hd : 0 < hi - lo + 1 := Nat.succ_pos _
  rw [Nat.div_lt_iff_lt_mul hd]
  have : v - lo < hi - lo + 1 := by omega
  calc (v - lo) * W < (hi - lo + 1) * W := Nat.mul_lt_mul_of_pos_right this hW
    _ = W * (hi - lo + 1) := Nat.mul_comm _ _

#print axioms reply_after_owed

end RemoteInput

/-
  Round 2: touch ids (T1), clipboard transfers (C1),
  per-output streams (S1).
-/

namespace RemoteInputTouch

/-! ## T1. Touch points from several sources share one seat -/

/-- A touch point held down: the source, the source's own slot, and the
id the seat's clients see (`wl_touch` id). -/
structure Pt where
  src : Nat
  slot : Nat
  id : Nat

/-- One more than every id held; 0 when nothing is down. -/
def nextId : List Pt → Nat
  | [] => 0
  | p :: ps => max (p.id + 1) (nextId ps)

theorem lt_nextId : ∀ (l : List Pt) (p : Pt), p ∈ l → p.id < nextId l
  | [], _, h => by cases h
  | q :: qs, p, h => by
    simp only [nextId]
    cases h with
    | head => omega
    | tail _ h' => have := lt_nextId qs p h'; omega

def ids (l : List Pt) : List Nat := l.map (·.id)

def holds (s k : Nat) (p : Pt) : Bool := p.src == s && p.slot == k

/-- Down from source `s`, slot `k`: a fresh seat id, unless `(s, k)` is
already down (then nothing). -/
def down (l : List Pt) (s k : Nat) : List Pt × Option Nat :=
  if l.any (holds s k) then (l, none)
  else (⟨s, k, nextId l⟩ :: l, some (nextId l))

theorem down_nodup (l : List Pt) (s k : Nat) (h : (ids l).Nodup) :
    (ids (down l s k).1).Nodup := by
  unfold down
  split
  · exact h
  · simp only [ids, List.map_cons]
    refine List.nodup_cons.mpr ⟨?_, h⟩
    intro hm
    obtain ⟨p, hp, he⟩ := List.mem_map.mp hm
    have := lt_nextId l p hp
    omega

/-- Up from `(s, k)`, and a source's end: both keep a sublist. -/
def up (l : List Pt) (s k : Nat) : List Pt := l.filter (fun p => !holds s k p)
def dropSrc (l : List Pt) (s : Nat) : List Pt := l.filter (fun p => p.src != s)

theorem filter_nodup (l : List Pt) (f : Pt → Bool) (h : (ids l).Nodup) :
    (ids (l.filter f)).Nodup :=
  List.Pairwise.sublist ((List.filter_sublist).map _) h

theorem up_nodup (l : List Pt) (s k : Nat) (h : (ids l).Nodup) : (ids (up l s k)).Nodup :=
  filter_nodup l _ h

theorem dropSrc_nodup (l : List Pt) (s : Nat) (h : (ids l).Nodup) :
    (ids (dropSrc l s)).Nodup :=
  filter_nodup l _ h

theorem dropSrc_clears (l : List Pt) (s : Nat) : ∀ p ∈ dropSrc l s, p.src ≠ s := by
  intro p hp
  have := (List.mem_filter.mp hp).2
  simpa using this

/-- Passing each source's slot through as the seat id: two sources that
both touch with their slot 0 give the seat id 0 twice. -/
def passthrough (l : List Pt) : List Nat := l.map (·.slot)

theorem passthrough_collides :
    ¬ (passthrough [⟨0, 0, 0⟩, ⟨1, 0, 1⟩]).Nodup := by
  simp [passthrough]

/-! ## C1. Clipboard transfers: whose fd, and closed once -/

/-- A transfer the compositor asked the portal's source for: serial, the
session that owns the selection, and the pipe fd to write into. -/
structure Tr where
  serial : Nat
  owner : Nat
  fd : Nat

def mine (sess serial : Nat) (t : Tr) : Bool := t.serial == serial && t.owner == sess

/-- Caelum's `SelectionWrite`: the fd only to the owning session. -/
def write (l : List Tr) (sess serial : Nat) : Option Nat :=
  (l.find? (mine sess serial)).map (·.fd)

/-- xdg-desktop-portal-kde 6.8.4: any clipboard-enabled session. -/
def writeKde (l : List Tr) (_sess serial : Nat) : Option Nat :=
  (l.find? (fun t => t.serial == serial)).map (·.fd)

theorem write_owner (l : List Tr) (sess serial fd : Nat)
    (h : write l sess serial = some fd) :
    ∃ t ∈ l, t.owner = sess ∧ t.serial = serial ∧ t.fd = fd := by
  unfold write at h
  cases hf : l.find? (mine sess serial) with
  | none => rw [hf] at h; cases h
  | some t =>
    rw [hf] at h
    have hm := List.mem_of_find?_eq_some hf
    have ht := List.find?_some hf
    simp [mine] at ht
    simp at h
    exact ⟨t, hm, ht.2, ht.1, h⟩

/-- Session 2 takes session 1's transfer under KDE's rule, not Caelum's. -/
theorem kde_leaks : writeKde [⟨0, 1, 7⟩] 2 0 = some 7 ∧ write [⟨0, 1, 7⟩] 2 0 = none :=
  ⟨rfl, rfl⟩

/-- Pending transfers and the fds already closed. -/
structure Board where
  pending : List Tr
  closed : List Nat

def fds (b : Board) : List Nat := b.closed ++ b.pending.map (·.fd)

/-- Close every pending transfer `p` selects (`SelectionWriteDone` of
one serial, the end of a session, a cancelled source, a stalled
transfer): its fd moves from pending to closed. -/
def closeWhere (b : Board) (p : Tr → Bool) : Board :=
  { pending := b.pending.filter (fun t => !p t),
    closed := b.closed ++ (b.pending.filter p).map (·.fd) }

theorem closeWhere_perm (b : Board) (p : Tr → Bool) :
    (fds (closeWhere b p)).Perm (fds b) := by
  unfold fds closeWhere
  simp only [List.append_assoc]
  apply List.Perm.append_left
  rw [← List.map_append]
  exact (List.filter_append_perm p b.pending).map _

/-- No fd is closed twice, and none is both closed and still pending,
whatever is closed in whatever order. -/
theorem closeWhere_nodup (b : Board) (p : Tr → Bool) (h : (fds b).Nodup) :
    (fds (closeWhere b p)).Nodup :=
  (closeWhere_perm b p).nodup_iff.mpr h

/-- After a session ends nothing of it is pending (no reader is left
waiting on a pipe its writer has forgotten). -/
theorem session_end_clears (b : Board) (s : Nat) :
    ∀ t ∈ (closeWhere b (fun t => t.owner == s)).pending, t.owner ≠ s := by
  intro t ht
  have := (List.mem_filter.mp ht).2
  simpa using this

/-! ## S1. Per-output streams never cost more pixels than the bounding box -/

/-- Outputs in a row, left to right, as (width, height). -/
def area : List (Nat × Nat) → Nat
  | [] => 0
  | (w, h) :: r => w * h + area r

def width : List (Nat × Nat) → Nat
  | [] => 0
  | (w, _) :: r => w + width r

def height : List (Nat × Nat) → Nat
  | [] => 0
  | (_, h) :: r => max h (height r)

theorem row_area_le : ∀ l : List (Nat × Nat), area l ≤ width l * height l
  | [] => Nat.le_refl _
  | (w, h) :: r => by
    have ih := row_area_le r
    simp only [area, width, height]
    have h1 : w * h ≤ w * max h (height r) := Nat.mul_le_mul_left _ (Nat.le_max_left _ _)
    have h2 : width r * height r ≤ width r * max h (height r) :=
      Nat.mul_le_mul_left _ (Nat.le_max_right _ _)
    rw [Nat.add_mul]
    omega

/-- A 2560x1440 output beside a 1920x1080 one: 5 760 000 pixels a frame
as two streams, 6 451 200 as one bounding-box stream. -/
theorem two_outputs :
    area [(2560, 1440), (1920, 1080)] = 5760000 ∧
    width [(2560, 1440), (1920, 1080)] * height [(2560, 1440), (1920, 1080)] = 6451200 :=
  ⟨rfl, rfl⟩

#print axioms down_nodup
#print axioms dropSrc_clears
#print axioms passthrough_collides
#print axioms write_owner
#print axioms closeWhere_nodup
#print axioms session_end_clears
#print axioms row_area_le

end RemoteInputTouch
