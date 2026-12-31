/-!
# MultiGpu: outputs on every GPU, rendered on one

Lean 4 core only; check with
`lean proofs/MultiGpu.lean`.

The primary GPU renders every output. An output on another card (a
*secondary*) shows a frame only after its pixels reach a buffer that card
scans out. Pixels are `Nat`, colours are `Nat`, a frame is a colour per
pixel and a region is a decidable set of pixels.

* MG1 `restore`: a swapchain buffer that holds frame `k` becomes frame
  `k + m` when the union of the `m` damages after `k` is copied into it.
  This is the copy the secondary's `DrmCompositor` asks for with its
  buffer age; the copy engine moves only those bytes.
* MG2 `must_cover`, `least`: the boundary. A copy that skips one changed
  pixel leaves that pixel wrong, so every correct copy contains the exact
  difference; the union of exact damages is the cheapest region a
  damage-only producer can name. A truncated damage history therefore has
  to fall back to the whole frame (`full_restores`).
* MG3 `never_imports_nvidia`: the path rule never imports a buffer an
  NVIDIA device allocated into another device (KWin's
  open-gpu-kernel-modules#1037; reproduced here as i915 `execbuf` ENOMEM).
* MG4 `dark_iff`: with Vulkan on the copying device every pair is lit
  except NVIDIA next to NVIDIA, the one boundary of the rule.
* MG5 `routes_by_card`: a page-flip event is routed by (card, CRTC); CRTC
  handles alone collide across cards.
* MG6 `source_must_match`: on every copied pixel the source has to be the
  target's own frame. Two outputs on one copy engine therefore cannot share
  one "current source": an aged buffer of output B repainted from output
  A's frame shows A (the review's bug 3; `wrong_source`).
* MG7 `lazy_no_master`, `lazy_lights`: secondaries are driven only while a
  monitor is connected. After any event a secondary with no connected
  connector is not driven (no DRM master, no copy engine), and one with a
  monitor is driven as soon as its setup succeeds, retried on every event.
-/

namespace MultiGpu

abbrev Frame := Nat → Nat
abbrev Region := Nat → Bool

/-- Copies `src` into `dst` on the pixels of `r`. -/
def copyOn (r : Region) (src dst : Frame) : Frame :=
  fun p => if r p then src p else dst p

def union (r s : Region) : Region := fun p => r p || s p

/-- `d` covers the change from `a` to `b`: outside `d` they agree. -/
def Covers (d : Region) (a b : Frame) : Prop := ∀ p, d p = false → a p = b p

/-- The union of the `m` damages after frame `k`: `d (k+1) ∪ … ∪ d (k+m)`. -/
def acc (d : Nat → Region) (k : Nat) : Nat → Region
  | 0 => fun _ => false
  | m + 1 => union (acc d k m) (d (k + m + 1))

/-- Outside the accumulated damage nothing changed since frame `k`. -/
theorem unchanged_outside (f : Nat → Frame) (d : Nat → Region)
    (hcov : ∀ j, Covers (d (j + 1)) (f j) (f (j + 1))) (k : Nat) :
    ∀ m p, acc d k m p = false → f k p = f (k + m) p := by
  intro m
  induction m with
  | zero => intro p _; rfl
  | succ m ih =>
    intro p h
    simp only [acc, union, Bool.or_eq_false_iff] at h
    have h1 := ih p h.1
    have h2 := hcov (k + m) p h.2
    rw [h1]
    exact h2

/-- MG1: copying the accumulated damage turns frame `k` into frame `k + m`. -/
theorem restore (f : Nat → Frame) (d : Nat → Region)
    (hcov : ∀ j, Covers (d (j + 1)) (f j) (f (j + 1))) (k m : Nat) :
    copyOn (acc d k m) (f (k + m)) (f k) = f (k + m) := by
  funext p
  unfold copyOn
  cases h : acc d k m p with
  | true => rfl
  | false => exact unchanged_outside f d hcov k m p h

/-- MG2: a copy that misses a changed pixel is wrong there. -/
theorem must_cover (r : Region) (a b : Frame) (p : Nat)
    (hp : r p = false) (hne : a p ≠ b p) : copyOn r b a ≠ b := by
  intro h
  have := congrFun h p
  simp [copyOn, hp] at this
  exact hne this

/-- MG2: every correct copy contains the exact difference. -/
theorem least (r : Region) (a b : Frame) (h : copyOn r b a = b) :
    ∀ p, a p ≠ b p → r p = true := by
  intro p hne
  cases hr : r p with
  | true => rfl
  | false => exact absurd h (must_cover r a b p hr hne)

/-- MG2: without a history the whole frame is always correct. -/
theorem full_restores (a b : Frame) : copyOn (fun _ => true) b a = b := by
  funext p; rfl

/-- The 1-pixel counterexample: one under-reported damage breaks `restore`. -/
example : copyOn (fun _ => false) (fun _ => 1) (fun _ => 0) ≠ (fun _ => 1) :=
  must_cover (fun _ => false) (fun _ => 0) (fun _ => 1) 0 rfl (by decide)

/-! ## The path rule -/

inductive Vendor
  | nvidia
  | mesa
  deriving DecidableEq

structure Gpu where
  id : Nat
  vendor : Vendor
  vulkan : Bool

inductive Path
  /-- The card is the primary. -/
  | native
  /-- The primary renders straight into buffers the secondary allocates. -/
  | direct
  /-- The primary's copy engine writes the secondary's linear buffers. -/
  | push
  /-- The secondary's copy engine reads the primary's linear buffer. -/
  | pull
  /-- No safe path: the outputs stay dark and say why. -/
  | dark
  deriving DecidableEq

/-- `udev::path_for` in `crates/caelum-comp/src/backend/multigpu.rs`. -/
def choose (p s : Gpu) : Path :=
  if p.id = s.id then .native
  else match p.vendor, s.vendor with
    | .mesa, .mesa => .direct
    | .nvidia, .mesa => if p.vulkan then .push else .dark
    | .mesa, .nvidia => if s.vulkan then .pull else .dark
    | .nvidia, .nvidia => .dark

/-- (allocating device, importing device) for every cross-device import a
path makes. -/
def imports (p s : Gpu) : Path → List (Gpu × Gpu)
  | .native => []
  | .direct => [(s, p)]
  | .push => [(s, p)]
  | .pull => [(p, s)]
  | .dark => []

/-- MG3: an NVIDIA-allocated buffer is only ever used by its own device. -/
theorem never_imports_nvidia (p s : Gpu) :
    ∀ x ∈ imports p s (choose p s), x.1.vendor = .nvidia → x.1.id = x.2.id := by
  intro x hx hv
  unfold choose at hx
  by_cases hid : p.id = s.id
  · simp [hid, imports] at hx
  · simp only [hid, ite_false] at hx
    cases hpv : p.vendor <;> cases hsv : s.vendor <;> simp [hpv, hsv] at hx
    · simp [imports] at hx
    · cases hp : p.vulkan <;> simp [hp, imports] at hx
      subst hx; simp [hsv] at hv
    · cases hs : s.vulkan <;> simp [hs, imports] at hx
      subst hx; simp [hpv] at hv
    · simp [imports] at hx
      subst hx; simp [hsv] at hv

/-- MG4: with Vulkan everywhere, only NVIDIA next to NVIDIA stays dark. -/
theorem dark_iff (p s : Gpu) (hp : p.vulkan = true) (hs : s.vulkan = true) :
    choose p s = .dark ↔ (p.id ≠ s.id ∧ p.vendor = .nvidia ∧ s.vendor = .nvidia) := by
  unfold choose
  by_cases hid : p.id = s.id
  · simp [hid]
  · simp only [hid, ite_false]
    cases hpv : p.vendor <;> cases hsv : s.vendor <;> simp [hp, hs, hid]

/-- This machine: NVIDIA renders, Intel and AMD receive by push. -/
example : choose ⟨3, .nvidia, true⟩ ⟨1, .mesa, true⟩ = .push := rfl
example : choose ⟨3, .nvidia, true⟩ ⟨0, .mesa, true⟩ = .push := rfl
/-- The monitor moved to the Intel port: Intel renders, NVIDIA pulls. -/
example : choose ⟨1, .mesa, true⟩ ⟨3, .nvidia, true⟩ = .pull := rfl

/-! ## Routing page flips -/

/-- A lit output: its card and its CRTC handle (per-card object id). -/
structure Lit where
  card : Nat
  crtc : Nat

def route (outs : List Lit) (card crtc : Nat) : Option Lit :=
  outs.find? (fun o => o.card == card && o.crtc == crtc)

def routeCrtcOnly (outs : List Lit) (crtc : Nat) : Option Lit :=
  outs.find? (fun o => o.crtc == crtc)

/-- MG5: keyed by card, the event reaches the output that flipped; keyed by
CRTC alone it can reach the other card's output. -/
theorem routes_by_card :
    let outs := [⟨1, 80⟩, ⟨3, 80⟩]
    (route outs 3 80).map (·.card) = some 3 ∧
    (routeCrtcOnly outs 80).map (·.card) = some 1 := by
  decide

/-! ## One source per output -/

/-- MG6: a copy that yields `b` took `b`'s own pixels on every copied pixel. -/
theorem source_must_match (r : Region) (s a b : Frame) (h : copyOn r s a = b) :
    ∀ p, r p = true → s p = b p := by
  intro p hp
  have := congrFun h p
  simp [copyOn, hp] at this
  exact this

/-- The review's trace: output B (colour 2) has damage left at pixel 0 for
an aged buffer; repainted from output A's frame (colour 1) it shows A. -/
theorem wrong_source :
    copyOn (fun p => p == 0) (fun _ => 1) (fun _ => 2) ≠ (fun _ => 2) := by
  intro h
  have := source_must_match (fun p => p == 0) (fun _ => 1) (fun _ => 2) (fun _ => 2) h 0 rfl
  exact absurd this (by decide)

/-! ## Lazy secondaries -/

/-- Whether a card stays driven after a rescan: the primary always; a
secondary while a connector is connected, or when they could not be read
(`none`). The rule of `udev::keep_card`. -/
def keep (primary : Bool) (connected : Option Nat) : Bool :=
  primary || connected != some 0

/-- One hotplug event on a card: an undriven card is set up when it has a
monitor and the setup succeeds (`setupOk`), a driven one is rescanned. -/
def step (primary driven setupOk : Bool) (connected : Nat) : Bool :=
  if driven then keep primary (some connected)
  else primary || (connected != 0 && setupOk)

/-- MG7: after any event a secondary with nothing connected is not driven:
no DRM master on free ports, no Vulkan device for them. -/
theorem lazy_no_master (driven setupOk : Bool) :
    step false driven setupOk 0 = false := by
  cases driven <;> rfl

/-- MG7: a secondary with a monitor is driven after the first event whose
setup succeeds, whatever happened before (every event retries). -/
theorem lazy_lights (driven : Bool) (c : Nat) (hc : c ≠ 0) :
    step false driven true c = true := by
  have hne : (c != 0) = true := by simp [hc]
  have hk : (some c != some 0) = true := by simp [hc]
  cases driven <;> simp [step, keep, hne, hk]

/-- The primary is never let go, monitor or not. -/
theorem primary_stays (driven setupOk : Bool) (c : Nat) :
    step true driven setupOk c = true := by
  cases driven <;> simp [step, keep]

end MultiGpu
