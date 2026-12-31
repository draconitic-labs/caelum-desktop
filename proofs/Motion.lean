/-
  Window animations and animated cursors.

  Checked with `lean proofs/Motion.lean`
  (Lean 4.36.0, core only, no Mathlib, no `sorry`).

  Each section names the expression in `crates/caelum-comp/src/wm/fx.rs`
  it is about and the design decision it supports.
-/

namespace Motion

/-! ## M1. `redirect` never jumps (KWin `TimeLine::setDirection`, Strict
source mode; `fx::Timeline::redirect`).

A timeline's progress is `elapsed / D` forward and `1 - elapsed / D`
backward. Over the common denominator `D` that is the numerator below.
Redirect flips the direction and sets `elapsed := D - elapsed`. The
numerator, and so the value of any curve, is unchanged at the switch.
Supports: squash, dialogparent and dimscreen interrupt by `redirect`
instead of cancel-and-restart, as KWin does. -/

def num (forward : Bool) (elapsed d : Nat) : Nat :=
  if forward then elapsed else d - elapsed

theorem redirect_continuous (forward : Bool) (e d : Nat) (h : e ≤ d) :
    num (!forward) (d - e) d = num forward e d := by
  cases forward <;> simp [num] <;> omega

/-! ## M2. Easing reflections (Qt `easing.cpp`; `fx::Curve::ease`).

Scaled by `N³` at `t = x / N`: `InCubic = x³`, `OutCubic = (x-N)³ + N³`.
`InCubic(1-t) = 1 - OutCubic(t)`. Consequence: a minimize (InCubic, frame
`a` → icon `b`) redirected at its end traces exactly a fresh restore
(OutCubic, `b` → `a`): the two paths of `fx` cannot disagree. -/

def inCubic (x : Int) : Int := x ^ 3
def outCubic (n x : Int) : Int := (x - n) ^ 3 + n ^ 3

theorem in_out_cubic_reflect (n x : Int) :
    inCubic (n - x) = n ^ 3 - outCubic n x := by
  simp only [inCubic, outCubic]; grind

/-- The position `a + v·(b - a)` with `v = InCubic(1 - s)` (the redirected
minimize) equals `b + v'·(a - b)` with `v' = OutCubic(s)` (a fresh
restore), all scaled by `N³`. -/
theorem redirected_minimize_is_restore (n x a b : Int) :
    n ^ 3 * a + inCubic (n - x) * (b - a) = n ^ 3 * b + outCubic n x * (a - b) := by
  simp only [inCubic, outCubic]; grind

/-- `InOutCubic` scaled by `2·N³`: `8x³` below the middle, else
`(2x - 2N)³ + 2N³`. -/
def inOutCubic2 (n x : Int) : Int :=
  if 2 * x < n then 8 * x ^ 3 else (2 * x - 2 * n) ^ 3 + 2 * n ^ 3

/-- `InOutCubic(1 - t) = 1 - InOutCubic(t)` on `[0, 1]`: the overview's
closing retraces its opening. -/
theorem inout_cubic_symmetric (n x : Int) (h1 : x ≤ n) :
    inOutCubic2 n (n - x) = 2 * n ^ 3 - inOutCubic2 n x := by
  unfold inOutCubic2
  by_cases ha : 2 * x < n
  · have hb : ¬ 2 * (n - x) < n := by omega
    simp only [ha, hb, ite_true, ite_false]; grind
  · by_cases hc : 2 * x = n
    · have hb : ¬ 2 * (n - x) < n := by omega
      simp only [ha, hb, ite_false]
      have : n = 2 * x := hc.symm
      subst this; grind
    · have hb : 2 * (n - x) < n := by omega
      simp only [ha, hb, ite_true, ite_false]; grind

/-! ## M3. KWin's clock at a fixed refresh (`AnimationClock::tick`;
`fx::Timeline::tick`).

The first tick gives 0; each later one `q = ⌊p / 10⁶⌋` ms for a frame of
`p` ns (below the 16 ms cap). After `n + 1` ticks `elapsed = n·q`. The
timeline is done at the first `n` with `n·q ≥ D`, which is `⌈D / q⌉`.
At the user's 239.76 Hz `q = 4`: a 200 ms effect takes 50 periods
(208.5 ms), so Caelum must replay the integer clock, not wall time. -/

theorem frames_to_finish (D q : Nat) (hq : 0 < q) :
    D ≤ (D + q - 1) / q * q ∧ ∀ m, m < (D + q - 1) / q → m * q < D := by
  obtain ⟨E, hE⟩ : ∃ E, E = D + q - 1 := ⟨_, rfl⟩
  rw [← hE]
  have h1 := Nat.div_add_mod E q
  have h2 := Nat.mod_lt E hq
  have hc : E / q * q = q * (E / q) := Nat.mul_comm _ _
  generalize E / q = c at *
  generalize E % q = r at *
  constructor
  · omega
  · intro m hm
    have h3 : m * q ≤ (c - 1) * q := Nat.mul_le_mul_right q (by omega)
    rw [Nat.sub_one_mul] at h3
    have h5 : q ≤ c * q := Nat.le_mul_of_pos_left q (by omega)
    generalize m * q = mq at *
    generalize c * q = cq at *
    generalize q * c = qc at *
    omega

/-- The user's mode: 594270 kHz / (2040 · 1215) = 239.76 Hz, a frame of
4170838 ns, so 4 whole ms per tick. -/
theorem owner_tick : 4170838 / 1000000 = 4 := by omega
theorem owner_200ms : (200 + 4 - 1) / 4 = 50 := by decide
theorem owner_250ms : (250 + 4 - 1) / 4 = 63 := by decide
theorem owner_150ms : (150 + 4 - 1) / 4 = 38 := by decide

/-! ## M4. The clock never runs ahead of real time (`fx::Timeline::tick`).

A tick adds `min(⌊Δ / 10⁶⌋, cap)` ms for a gap of `Δ` ns. Over any frame
sequence the elapsed milliseconds are at most the real time: a dropped
frame slows the motion, it never skips ahead. -/

def ticks (cap : Nat) : List Nat → Nat
  | [] => 0
  | d :: ds => min (d / 1000000) cap + ticks cap ds

theorem ticks_le_real (cap : Nat) (ds : List Nat) :
    ticks cap ds * 1000000 ≤ ds.foldr (· + ·) 0 := by
  induction ds with
  | nil => simp [ticks]
  | cons d ds ih =>
    show (min (d / 1000000) cap + ticks cap ds) * 1000000 ≤ d + List.foldr (· + ·) 0 ds
    have h1 : min (d / 1000000) cap ≤ d / 1000000 := Nat.min_le_left _ _
    have h2 : d / 1000000 * 1000000 ≤ d := Nat.div_mul_le_self d 1000000
    have h3 : min (d / 1000000) cap * 1000000 ≤ d / 1000000 * 1000000 :=
      Nat.mul_le_mul_right _ h1
    rw [Nat.add_mul]
    exact Nat.add_le_add (Nat.le_trans h3 h2) ih

/-! ## M5. A held SHM texture is frozen once evicted (smithay
`GlesRenderer::import_shm_buffer`; `fx::snapshot`).

Model of the per-surface cache: one slot `(id, size)`. A commit of size
`s` writes the slot's texture if its size is `s`, else a fresh id (all
issued ids are `< next`) which then fills the slot. A texture `h` that is
not in the slot and was issued before is never written again, whatever
the commits. Supports: closed windows (no commits at all) and the
maximize crossfade (the new size evicts the old texture) keep their
pixels by handle, with no offscreen copy. -/

structure Cache where
  slot : Option (Nat × Nat)   -- (texture id, size)
  next : Nat                  -- next fresh id

/-- One commit of size `s`: the new cache and the texture written. -/
def commit (c : Cache) (s : Nat) : Cache × Nat :=
  match c.slot with
  | some (id, sz) =>
    if sz = s then (c, id) else ({ slot := some (c.next, s), next := c.next + 1 }, c.next)
  | none => ({ slot := some (c.next, s), next := c.next + 1 }, c.next)

def slotId (c : Cache) : Option Nat := c.slot.map Prod.fst

/-- `h` is safe: issued before, and not the slot's texture. -/
def Safe (h : Nat) (c : Cache) : Prop := h < c.next ∧ slotId c ≠ some h

theorem commit_safe (h : Nat) (c : Cache) (s : Nat) (hs : Safe h c) :
    (commit c s).2 ≠ h ∧ Safe h (commit c s).1 := by
  obtain ⟨hn, hslot⟩ := hs
  unfold commit
  cases hc : c.slot with
  | none =>
    simp only [Safe, slotId]
    refine ⟨by omega, by omega, ?_⟩
    simp; omega
  | some p =>
    obtain ⟨id, sz⟩ := p
    have hid : id ≠ h := by
      intro e; apply hslot; simp [slotId, hc, e]
    by_cases e : sz = s
    · simp only [e, ite_true]
      exact ⟨hid, hn, hslot⟩
    · simp only [e, ite_false, Safe, slotId]
      refine ⟨by omega, by omega, ?_⟩
      simp; omega

/-- Over any sequence of commits, a safe texture is never written. -/
theorem held_texture_frozen (h : Nat) :
    ∀ (ss : List Nat) (c : Cache), Safe h c →
      ∀ c' w, (c', w) ∈ (ss.foldl (fun (acc : Cache × List (Cache × Nat)) s =>
        let r := commit acc.1 s; (r.1, acc.2 ++ [r])) (c, [])).2 → w ≠ h := by
  intro ss
  -- Generalise over the accumulated log.
  suffices H : ∀ (ss : List Nat) (c : Cache) (log : List (Cache × Nat)),
      Safe h c → (∀ c' w, (c', w) ∈ log → w ≠ h) →
      ∀ c' w, (c', w) ∈ (ss.foldl (fun (acc : Cache × List (Cache × Nat)) s =>
        let r := commit acc.1 s; (r.1, acc.2 ++ [r])) (c, log)).2 → w ≠ h by
    intro c hc
    exact H ss c [] hc (by simp)
  intro ss
  induction ss with
  | nil => intro c log _ hlog; simpa using hlog
  | cons s ss ih =>
    intro c log hc hlog
    simp only [List.foldl]
    have ⟨hw, hc'⟩ := commit_safe h c s hc
    apply ih _ _ hc'
    intro c' w hm
    rcases List.mem_append.mp hm with hm | hm
    · exact hlog c' w hm
    · have hw' := congrArg Prod.snd (List.mem_singleton.mp hm)
      simp only at hw'
      rw [hw']; exact hw

/-- A slot that changes size evicts the old texture: it becomes safe. -/
theorem resize_evicts (c : Cache) (id sz s : Nat) (hslot : c.slot = some (id, sz))
    (hlt : id < c.next) (hne : sz ≠ s) : Safe id (commit c s).1 := by
  simp only [commit, hslot, hne, ite_false, Safe, slotId]
  refine ⟨by omega, ?_⟩
  simp; omega

/-! ## M6. Every effect is one axis-aligned affine map (`fx::Visual`).

Per axis an effect maps a coordinate `x ↦ s·x + t`. Composition stays in
the family, so an effect inside the overview's rescale, under the zoom, or
on a sliding desktop is still one `RescaleRenderElement` plus a location:
the same single pass, no offscreen render. And KWin's centred scale
(translate by `(1 - f)·w / 2`) keeps the frame's centre fixed. -/

theorem affine_closed (s1 t1 s2 t2 x : Int) :
    s2 * (s1 * x + t1) + t2 = (s2 * s1) * x + (s2 * t1 + t2) := by grind

/-- Scaled by 2 to stay in `Int`: left edge `2x + (1 - f)·w`, width `2f·w`;
the centre `2x + (1-f)w + f·w` is the frame's `2x + w`. Here `f` is a
fraction `fn / fd`, everything multiplied by `fd`. -/
theorem centred_scale_keeps_centre (x w fn fd : Int) :
    (2 * x * fd + (fd - fn) * w) + fn * w = fd * (2 * x + w) := by grind

/-! ## M7. The tint is skipped exactly when it is the identity
(`fx::FxElement::draw`).

KWin's saturation is `mix(Y, c, S) = Y + S·(c - Y)` and brightness a
factor `B` (linear light). At `S = 1, B = 1` the colour is unchanged, so
the renderer keeps the default program (and opaque regions, and scan-out)
for every window that is not dimmed: no gamma round trip, bit-identical
output. -/

theorem mix_one (y c : Int) : y + 1 * (c - y) = c := by grind
theorem brightness_one (c : Int) : 1 * c = c := by grind

/-! ## M8. Show desktop (`effects::aperture_corners`, `aperture_target`).

KWin's `offToCorners` lets each corner take its nearest window, then deals
the rest out, `⌈n/4⌉` to a corner minus the one already taken. Four
corners of `⌈n/4⌉` places hold every window, so no window is left without
a corner (KWin would leave it unanimated). And KWin's `Position` with
anchors is a translation linear in the eased value `v` (the frame does not
move during the effect): `dest − (src + v·(tgt − src))` with
`dest = from + v·(to − from)` equals `(from − src) + v·((to − tgt) −
(from − src))`, so the port's `Translation` from `from − src` to
`to − tgt` draws the same picture. Values scaled to `Int`. -/

theorem aperture_capacity (n : Nat) : n ≤ 4 * ((n + 3) / 4) := by omega

theorem position_is_translation (src tgt frm to v : Int) :
    (frm + v * (to - frm)) - (src + v * (tgt - src))
      = (frm - src) + v * ((to - tgt) - (frm - src)) := by grind

/-! ## M9. The slide moves desktops rigidly (`slide::Slide::offset`).

Desktop `d` is drawn at `(g_d − p)·(W + G)` for paint position `p`; two
neighbours on the grid are always `W + G` apart whatever `p` is (before
KWin's truncation to whole pixels), so the desktops slide as one strip
with the 45 px (20 px) gap between them, and the strip's position is the
spring's alone. -/

theorem slide_rigid (g p w gap : Int) :
    ((g + 1) - p) * (w + gap) - (g - p) * (w + gap) = w + gap := by grind

/-! ## M10. The kscreen fade is one black quad (`fx::screen_fade`).

KWin multiplies an opaque pixel's brightness by `k` in the output's light:
`enc (k · dec x)`. Blending black with alpha `a` gives `(1 − a)·x`. With a
multiplicative decoding (`dec (a·b) = dec a · dec b`, true of the pure
power `x^2.2`) and `e = enc k` (so `dec e = k`), the quad with
`a = 1 − e` decodes to `k · dec x` for every `x`. Values in `Int` stand for
the ring; the claim is algebraic. It fails where `dec` has an offset (the
EDID description's black level). -/

theorem kscreen_overlay (dec : Int → Int) (hmul : ∀ a b, dec (a * b) = dec a * dec b)
    (e k x : Int) (he : dec e = k) :
    dec ((1 - (1 - e)) * x + (1 - e) * 0) = k * dec x := by
  have h : (1 - (1 - e)) * x + (1 - e) * 0 = e * x := by grind
  rw [h, hmul, he]

/-! ## M11. One pending ping per client clears each window when KWin would.

`IsFirst D t d`: `d` is the client's first dispatch at or after `t`. A
window pinged at `tᵢ` while the ping sent at `t₁ ≤ tᵢ` is pending
(`tᵢ ≤ d`, the dispatch that will answer it) is answered by that same
dispatch, which is also its own first dispatch (KWin's outcome). -/

def IsFirst (D : List Nat) (t d : Nat) : Prop :=
  d ∈ D ∧ t ≤ d ∧ ∀ d' ∈ D, t ≤ d' → d ≤ d'

theorem joined_ping_same_pong (D : List Nat) (t1 ti d : Nat)
    (h : IsFirst D t1 d) (h1 : t1 ≤ ti) (hi : ti ≤ d) : IsFirst D ti d := by
  obtain ⟨hd, -, hmin⟩ := h
  exact ⟨hd, hi, fun d' hd' hti => hmin d' hd' (Nat.le_trans h1 hti)⟩

theorem first_unique (D : List Nat) (t d e : Nat) (hd : IsFirst D t d) (he : IsFirst D t e) :
    d = e :=
  Nat.le_antisymm (hd.2.2 e he.1 he.2.1) (he.2.2 d hd.1 hd.2.1)

/-! ## M14. A window's corner clip follows any effect's map (`corners::Clip`).

An effect maps every element of a window, and its frame, by the same
`x ↦ o + (x − o)·s` per axis (M6). The frame relative to the mapped
element is the old offset scaled, and its size the old size scaled, so
`Clip::in_dst` needs only the element's geometry when made, its frame
then, and where the element is drawn (`dst`), whatever the map (and
whatever zoom adds on top, another map of the same form). -/

theorem clip_follows_map (o f g s : Int) :
    (o + (f - o) * s) - (o + (g - o) * s) = (f - g) * s := by
  simp only [Int.sub_mul]
  omega

theorem clip_size_follows_map (o f w s : Int) :
    (o + (f + w - o) * s) - (o + (f - o) * s) = w * s := by
  simp only [Int.sub_mul, Int.add_mul]
  omega

/-! ## M15. A close joined to a pending ping asks to kill when KWin would.

A Wayland close at `tᵢ` while the client's ping sent at `t₁ ≤ tᵢ` is
pending (`IsFirst D t₁ d`, `tᵢ ≤ d`) keeps its own deadline `tᵢ + T` and
is cleared by the pending ping's pong at `d`. KWin pings again at `tᵢ` and
asks at `tᵢ + T` unless its own pong, at the first dispatch `e` at or
after `tᵢ`, came first. Both ask exactly when `d > tᵢ + T`. -/

theorem joined_close_asks_as_kwin (D : List Nat) (t1 ti d e T : Nat)
    (h : IsFirst D t1 d) (h1 : t1 ≤ ti) (hi : ti ≤ d) (he : IsFirst D ti e) :
    (ti + T < d ↔ ti + T < e) := by
  have := first_unique D ti d e (joined_ping_same_pong D t1 ti d h h1 hi) he
  subst this
  exact Iff.rfl

/-! ## M16. A premultiplied conversion commutes with coverage.

`color.rs` `Params::convert_color` converts a premultiplied colour
`(c, a)` as `(f (c / a) * a, a)` for any per-channel map `f` (and leaves
`a = 0` as it is). Scaling the colour by `k` (an element's alpha, a
corner pixel's coverage) before or after converting gives the same
result, so a clipped solid converts once per draw and its partly covered
pixels multiply the converted colour (`corners::draw_solid`,
`fx::draw_clipped`). Over the rationals; the `f32` program differs by
rounding. -/

def premul (f : Rat → Rat) (c a : Rat) : Rat := if a = 0 then c else f (c / a) * a

theorem div_scale (k c a : Rat) (hk : k ≠ 0) : (k * c) / (k * a) = c / a := by
  rw [Rat.div_def, Rat.div_def, Rat.inv_mul_rev]
  rw [Rat.mul_comm k c, Rat.mul_assoc, ← Rat.mul_assoc k, Rat.mul_comm k a⁻¹, Rat.mul_assoc,
    Rat.mul_inv_cancel k hk, Rat.mul_one]

theorem convert_scale (f : Rat → Rat) (k c a : Rat) (hk : k ≠ 0) :
    premul f (k * c) (k * a) = k * premul f c a := by
  unfold premul
  by_cases ha : a = 0
  · subst ha
    simp [Rat.mul_zero]
  · have hka : k * a ≠ 0 := by
      intro h
      rcases Rat.mul_eq_zero.mp h with h | h
      · exact hk h
      · exact ha h
    simp only [hka, ha, ite_false]
    rw [div_scale k c a hk, Rat.mul_comm k a, ← Rat.mul_assoc, Rat.mul_comm (f (c / a) * a) k]

/-- Every coverage, 0 (a pixel not drawn) included. -/
theorem convert_coverage (f : Rat → Rat) (k c a : Rat) :
    premul f (k * c) (k * a) = k * premul f c a := by
  by_cases hk : k = 0
  · subst hk
    simp [premul, Rat.zero_mul]
  · exact convert_scale f k c a hk

end Motion
