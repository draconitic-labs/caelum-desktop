/-
Event sounds.

§1 Uploads to the server's sample cache: a lower bound on the bytes any
schedule must send to play a sequence of sounds, and the lazy schedule
(upload just before a sample's first play) that attains it. This is the
choice of `pa.rs`'s sample cache over streaming each sound.

§2 Do Not Disturb muting the event role (Plasma's `Globals.qml`
`onInhibitedChanged`, `sound::set_quiet`): unmute only what we muted;
recovery after a crash; the outside change Plasma also loses.

§3 The bell throttle (KWin's 100 ms `m_audioThrottleTimer`, in
caelum-comp before IPC): at most W / 100 + 1 plays in any window of W ms.

Lean 4.36.0, core only. Check: `lean proofs/EventSounds.lean`.
-/

/-! ## 1. Sample uploads

Samples are numbered. A schedule is a list of actions sent to the server.
`validFrom h` says every play names a sample uploaded earlier (`h`: the
samples uploaded so far). There is no eviction here; §1's boundary is
eviction. -/

inductive Act where
  | up (s : Nat)
  | play (s : Nat)

def plays : List Act → List Nat
  | [] => []
  | .up _ :: as => plays as
  | .play s :: as => s :: plays as

def ups : List Act → List Nat
  | [] => []
  | .up s :: as => s :: ups as
  | .play _ :: as => ups as

def validFrom : List Nat → List Act → Prop
  | _, [] => True
  | h, .up s :: as => validFrom (s :: h) as
  | h, .play s :: as => s ∈ h ∧ validFrom h as

def sumSize (size : Nat → Nat) : List Nat → Nat
  | [] => 0
  | s :: l => size s + sumSize size l

/-- Bytes sent: each upload carries its PCM (`size`), each play `p` bytes. -/
def cost (size : Nat → Nat) (p : Nat) (as : List Act) : Nat :=
  sumSize size (ups as) + p * (plays as).length

/-- First occurrences of `l` that are not in `seen`, in order: the samples a
lazy client uploads. -/
def firstsFrom : List Nat → List Nat → List Nat
  | _, [] => []
  | seen, s :: l => if s ∈ seen then firstsFrom seen l else s :: firstsFrom (s :: seen) l

def nd : List Nat → Prop
  | [] => True
  | x :: l => x ∉ l ∧ nd l

theorem played_was_uploaded :
    ∀ (as : List Act) (h : List Nat), validFrom h as → ∀ s ∈ plays as, s ∈ h ∨ s ∈ ups as := by
  intro as
  induction as with
  | nil => intro h _ s hs; simp [plays] at hs
  | cons a as ih =>
    intro h hv s hs
    cases a with
    | up t =>
      simp only [validFrom] at hv
      simp only [plays] at hs
      rcases ih (t :: h) hv s hs with h1 | h1
      · simp only [List.mem_cons] at h1
        rcases h1 with h2 | h2
        · right; simp [ups, h2]
        · left; exact h2
      · right; simp [ups, h1]
    | play t =>
      simp only [validFrom] at hv
      simp only [plays, List.mem_cons] at hs
      rcases hs with h1 | h1
      · left; rw [h1]; exact hv.1
      · simpa [ups] using ih h hv.2 s h1

theorem firsts_mem : ∀ (l seen : List Nat) (s : Nat), s ∈ firstsFrom seen l → s ∈ l ∧ s ∉ seen := by
  intro l
  induction l with
  | nil => intro seen s hs; simp [firstsFrom] at hs
  | cons x l ih =>
    intro seen s hs
    simp only [firstsFrom] at hs
    split at hs
    · have := ih seen s hs
      exact ⟨List.mem_cons_of_mem x this.1, this.2⟩
    · rename_i hx
      simp only [List.mem_cons] at hs
      rcases hs with h1 | h1
      · rw [h1]; exact ⟨List.mem_cons_self, hx⟩
      · have := ih (x :: seen) s h1
        simp only [List.mem_cons, not_or] at this
        exact ⟨List.mem_cons_of_mem x this.1, this.2.2⟩

theorem firsts_nd : ∀ (l seen : List Nat), nd (firstsFrom seen l) := by
  intro l
  induction l with
  | nil => intro seen; simp [firstsFrom, nd]
  | cons x l ih =>
    intro seen
    simp only [firstsFrom]
    split
    · exact ih seen
    · refine ⟨?_, ih (x :: seen)⟩
      intro hx
      have := (firsts_mem l (x :: seen) x hx).2
      simp at this

theorem sum_erase (size : Nat → Nat) :
    ∀ (u : List Nat) (x : Nat), x ∈ u → sumSize size u = size x + sumSize size (u.erase x) := by
  intro u
  induction u with
  | nil => intro x hx; simp at hx
  | cons y u ih =>
    intro x hx
    by_cases hxy : y = x
    · subst hxy; simp [sumSize, List.erase_cons_head]
    · have hx' : x ∈ u := by
        simp only [List.mem_cons] at hx
        rcases hx with h | h
        · exact absurd h.symm hxy
        · exact h
      rw [List.erase_cons_tail (by simpa using hxy)]
      simp only [sumSize]
      rw [ih x hx']
      omega

/-- A list without repeats, all of whose members occur in `u`, weighs at
most `u`. -/
theorem sum_le_of_sub (size : Nat → Nat) :
    ∀ (d u : List Nat), nd d → (∀ x ∈ d, x ∈ u) → sumSize size d ≤ sumSize size u := by
  intro d
  induction d with
  | nil => intro u _ _; simp [sumSize]
  | cons x d ih =>
    intro u hnd hsub
    have hx : x ∈ u := hsub x List.mem_cons_self
    rw [sum_erase size u x hx]
    simp only [sumSize]
    have : sumSize size d ≤ sumSize size (u.erase x) := by
      apply ih _ hnd.2
      intro y hy
      have hne : y ≠ x := fun h => hnd.1 (h ▸ hy)
      exact (List.mem_erase_of_ne hne).2 (hsub y (List.mem_cons_of_mem x hy))
    omega

/-- **Lower bound.** Any valid schedule that plays `plays as` (the server
starting without our samples) sends at least the PCM of each distinct
sample once, plus one play message per play. -/
theorem cost_lower_bound (size : Nat → Nat) (p : Nat) (as : List Act) (hv : validFrom [] as) :
    sumSize size (firstsFrom [] (plays as)) + p * (plays as).length ≤ cost size p as := by
  unfold cost
  have : sumSize size (firstsFrom [] (plays as)) ≤ sumSize size (ups as) := by
    apply sum_le_of_sub size _ _ (firsts_nd _ _)
    intro x hx
    have hp := (firsts_mem _ _ x hx).1
    rcases played_was_uploaded as [] hv x hp with h | h
    · simp at h
    · exact h
  omega

/-- The lazy schedule: upload a sample just before its first play. -/
def lazyFrom : List Nat → List Nat → List Act
  | _, [] => []
  | seen, s :: l => if s ∈ seen then .play s :: lazyFrom seen l else .up s :: .play s :: lazyFrom (s :: seen) l

theorem lazy_plays : ∀ (l seen : List Nat), plays (lazyFrom seen l) = l := by
  intro l
  induction l with
  | nil => intro seen; simp [lazyFrom, plays]
  | cons x l ih =>
    intro seen
    simp only [lazyFrom]
    split <;> simp [plays, ih]

theorem lazy_ups : ∀ (l seen : List Nat), ups (lazyFrom seen l) = firstsFrom seen l := by
  intro l
  induction l with
  | nil => intro seen; simp [lazyFrom, ups, firstsFrom]
  | cons x l ih =>
    intro seen
    simp only [lazyFrom, firstsFrom]
    split <;> simp [ups, ih]

theorem lazy_valid : ∀ (l seen : List Nat), validFrom seen (lazyFrom seen l) := by
  intro l
  induction l with
  | nil => intro seen; simp [lazyFrom, validFrom]
  | cons x l ih =>
    intro seen
    simp only [lazyFrom]
    split
    · rename_i hx; exact ⟨hx, ih seen⟩
    · exact ⟨List.mem_cons_self, ih (x :: seen)⟩

/-- **Attained.** The lazy schedule is valid and costs exactly the bound. -/
theorem lazy_cost (size : Nat → Nat) (p : Nat) (ps : List Nat) :
    validFrom [] (lazyFrom [] ps) ∧
    cost size p (lazyFrom [] ps) = sumSize size (firstsFrom [] ps) + p * ps.length := by
  refine ⟨lazy_valid ps [], ?_⟩
  simp [cost, lazy_plays, lazy_ups]

/-- Streaming each event instead (libcanberra's volatile path) sends the
PCM every time: for a sound played twice it costs strictly more as soon as
the sound is bigger than nothing. -/
theorem stream_loses (size : Nat → Nat) (p s : Nat) (hs : 0 < size s) :
    cost size p (lazyFrom [] [s, s]) < 2 * (size s + p) := by
  simp [cost, lazyFrom, plays, ups, sumSize]
  omega

/-! ## 2. Do Not Disturb

`muted`: the stream-restore entry `sink-input-by-media-role:event`;
`ours`: the shell muted it (the flag file, Plasma's
`NotificationSoundsMuted`). -/

structure St where
  muted : Bool
  ours : Bool
deriving DecidableEq

def quietOn (s : St) : St := if s.muted then s else ⟨true, true⟩
def quietOff (s : St) : St := if s.ours then ⟨false, false⟩ else s
/-- At start (after a crash, say): undo our own mute if not quiet now. -/
def start (quiet : Bool) (s : St) : St := if s.ours && !quiet then ⟨false, false⟩ else s
/-- Someone else (a mixer) sets the mute. -/
def outside (b : Bool) (s : St) : St := ⟨b, s.ours⟩

/-- Quiet toggles: `true` = quiet on, `false` = quiet off. -/
def run : List Bool → St → St
  | [], s => s
  | true :: l, s => run l (quietOn s)
  | false :: l, s => run l (quietOff s)

theorem dnd_round_trip (m : Bool) : (quietOff (quietOn ⟨m, false⟩)).muted = m := by
  cases m <;> rfl

/-- The user's own mute (muted, not ours) survives any toggling. -/
theorem never_unmute_foreign : ∀ (l : List Bool), (run l ⟨true, false⟩) = ⟨true, false⟩ := by
  intro l
  induction l with
  | nil => rfl
  | cons b l ih => cases b <;> simpa [run, quietOn, quietOff] using ih

/-- `ours → muted` holds through every toggle and start. -/
theorem ours_implies_muted (s : St) (h : s.ours → s.muted) :
    ((quietOn s).ours → (quietOn s).muted) ∧ ((quietOff s).ours → (quietOff s).muted) ∧
    ∀ q, (start q s).ours → (start q s).muted := by
  cases s with
  | mk m o => cases m <;> cases o <;> simp_all [quietOn, quietOff, start]

/-- A crash while quiet (state `⟨true, true⟩` persisted), then a start with
quiet off: the entry is unmuted, as before DND. With quiet still on, it
stays muted and ours, so the next `quietOff` unmutes it. -/
theorem restart_recovers :
    (start false ⟨true, true⟩).muted = false ∧
    start true ⟨true, true⟩ = ⟨true, true⟩ ∧ (quietOff (start true ⟨true, true⟩)).muted = false := by
  decide

/-- The boundary, kept for parity with Plasma: an outside mute *during*
DND is undone when DND ends. -/
theorem foreign_change_lost : (quietOff (outside true (quietOn ⟨false, false⟩))).muted = false := by
  decide

/-! ## 3. The bell throttle

`acc last ts`: the rings at times `ts` (ms) that play, given the last
played time. No ordering of `ts` is assumed. -/

def acc : Option Nat → List Nat → List Nat
  | _, [] => []
  | none, t :: ts => t :: acc (some t) ts
  | some l, t :: ts => if l + 100 ≤ t then t :: acc (some t) ts else acc (some l) ts

def gapped : List Nat → Prop
  | [] => True
  | x :: l => (∀ y ∈ l, x + 100 ≤ y) ∧ gapped l

theorem acc_after : ∀ (ts : List Nat) (l : Nat), ∀ y ∈ acc (some l) ts, l + 100 ≤ y := by
  intro ts
  induction ts with
  | nil => intro l y hy; simp [acc] at hy
  | cons t ts ih =>
    intro l y hy
    simp only [acc] at hy
    split at hy
    · rename_i hlt
      simp only [List.mem_cons] at hy
      rcases hy with h | h
      · omega
      · have := ih t y h; omega
    · exact ih l y hy

theorem acc_gapped : ∀ (ts : List Nat) (o : Option Nat), gapped (acc o ts) := by
  intro ts
  induction ts with
  | nil => intro o; cases o <;> simp [acc, gapped]
  | cons t ts ih =>
    intro o
    cases o with
    | none => exact ⟨acc_after ts t, ih (some t)⟩
    | some l =>
      simp only [acc]
      split
      · exact ⟨acc_after ts t, ih (some t)⟩
      · exact ih (some l)

theorem gapped_filter (p : Nat → Bool) : ∀ (l : List Nat), gapped l → gapped (l.filter p) := by
  intro l
  induction l with
  | nil => intro _; simp [gapped]
  | cons x l ih =>
    intro hg
    simp only [List.filter_cons]
    split
    · refine ⟨?_, ih hg.2⟩
      intro y hy
      exact hg.1 y (List.mem_filter.1 hy).1
    · exact ih hg.2

theorem gapped_window : ∀ (l : List Nat) (lo hi : Nat), gapped l →
    (∀ t ∈ l, lo ≤ t ∧ t ≤ hi) → l.length * 100 ≤ hi - lo + 100 := by
  intro l
  induction l with
  | nil => intro lo hi _ _; simp
  | cons x l ih =>
    intro lo hi hg hw
    have hx := hw x List.mem_cons_self
    have hl : l.length * 100 ≤ hi - (x + 100) + 100 :=
      ih (x + 100) hi hg.2 (fun t ht => ⟨hg.1 t ht, (hw t (List.mem_cons_of_mem x ht)).2⟩)
    rw [List.length_cons]
    match l, hl, hg with
    | [], _, _ => simp only [List.length_nil]; omega
    | y :: l', hl, hg =>
      have hy : x + 100 ≤ y := hg.1 y List.mem_cons_self
      have hy2 : y ≤ hi := (hw y (List.mem_cons_of_mem x List.mem_cons_self)).2
      have hlo : lo ≤ x := hx.1
      generalize (y :: l').length = n at hl ⊢
      omega

/-- **Throttle bound.** In any window `[a, a + W]` at most `W / 100 + 1`
rings play, however many arrive. -/
theorem throttle_bound (ts : List Nat) (a W : Nat) :
    ((acc none ts).filter (fun t => decide (a ≤ t ∧ t ≤ a + W))).length ≤ W / 100 + 1 := by
  have hg := gapped_filter (fun t => decide (a ≤ t ∧ t ≤ a + W)) _ (acc_gapped ts none)
  have hw := gapped_window _ a (a + W) hg (fun t ht => by
    have := (List.mem_filter.1 ht).2
    simpa using this)
  omega
