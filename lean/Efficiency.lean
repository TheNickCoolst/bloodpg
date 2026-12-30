/-
  Cost models behind the tuning constants of bloodpg.

  Everything here is checked by Lean 4 without further libraries:  lean lean/Efficiency.lean
  Measured inputs (52-thread machine, times in µs) are marked "measured"; everything else is proved
  or computed from them. The constants at the end of each section are the ones used in src/.
-/

/-! ## 1. How many threads should a query use? (`src/query.blood`, `thread_count`)

`W` is the CPU time of the query on one thread, `n` the number of processors. Waking a thread costs
`k`, so `p` threads need `W + k · p` in total. Threads also slow each other down through shared
caches, but that happens whoever the threads belong to: leaving processors idle does not avoid it.

Two stricter rules were computed first and rejected after measuring them:
* at most 18 threads, counting the slowdown as waste: half the CPU time, but 31 % slower when idle;
* equal shares of the processors per query: 41 % slower with four queries at a time, because a share
  is wasted while its query does something on one thread. -/
namespace Threads

/-- measured: CPU cost of waking one more thread, in µs. -/
def k : Nat := 250

def cpu (W p : Nat) : Nat := W + k * p

/-- The rule: all processors, unless waking them would cost more than the query itself. -/
def threads (W n : Nat) : Nat := min n (max 1 (W / k))

/-- No query with at least 0.25 ms of work needs more than twice the CPU time it has to. -/
theorem cpu_at_most_twice (W n : Nat) (h : k ≤ W) : cpu W (threads W n) ≤ 2 * W := by
  have h1 : 1 ≤ W / k := by
    rw [Nat.le_div_iff_mul_le (by decide)]; omega
  have h2 : threads W n ≤ W / k := by unfold threads; omega
  have h3 : k * threads W n ≤ k * (W / k) := Nat.mul_le_mul_left k h2
  have h4 : k * (W / k) ≤ W := Nat.mul_div_le W k
  unfold cpu; omega

/-- A query that gets fewer than all processors is done quickly anyway: every thread has less than
2k = 0.5 ms to do. -/
theorem small_is_fast (W n : Nat) (h : threads W n < n) : W < threads W n * (2 * k) := by
  have h1 : threads W n = max 1 (W / k) := by unfold threads at *; omega
  have h2 : W < k * (W / k) + k := by
    have := Nat.div_add_mod W k
    have := Nat.mod_lt W (show 0 < k by decide)
    omega
  rw [h1]
  unfold k at *
  omega

/-- The work is cut into more pieces than threads, and each thread takes the next piece when it is
done with one. As long as pieces are left all threads are busy, so when the last piece `c` starts,
`p * start` is at most the work before it. Then the query ends at most one piece later than with a
perfect split, even if a thread wakes up late or is slowed down. -/
theorem pieces_bound (p W c cmax start : Nat) (hp : 1 ≤ p) (hc : c ≤ cmax)
    (busy : p * start + c ≤ W) : p * (start + c) ≤ W + (p - 1) * cmax := by
  obtain ⟨q, rfl⟩ : ∃ q, p = q + 1 := ⟨p - 1, by omega⟩
  simp only [Nat.add_sub_cancel]
  have h1 : q * c ≤ q * cmax := Nat.mul_le_mul_left q hc
  have e : (q + 1) * (start + c) = (q + 1) * start + (q * c + c) := by grind
  omega

/-- Four pieces per thread: at most a quarter longer than a perfect split. -/
theorem four_pieces (p W start : Nat) (hp : 1 ≤ p) (busy : p * start + W / (4 * p) ≤ W) :
    4 * (p * (start + W / (4 * p))) ≤ 5 * W := by
  have h := pieces_bound p W (W / (4 * p)) (W / (4 * p)) start hp (Nat.le_refl _) busy
  have h2 : (p - 1) * (W / (4 * p)) * 4 ≤ W := by
    have h3 : (p - 1) * (W / (4 * p)) ≤ p * (W / (4 * p)) := Nat.mul_le_mul_right _ (by omega)
    have h4 : (4 * p) * (W / (4 * p)) ≤ W := Nat.mul_div_le W (4 * p)
    have e : (4 * p) * (W / (4 * p)) = 4 * (p * (W / (4 * p))) := by grind
    omega
  omega

/-- With few statements running, unused processors cost nothing, so a query may start more threads
than the rule allows: together at most four per processor. Measured: with 1 to 4 sessions all threads
are best even for small queries, with 16 and more the rule is. -/
def withSpare (W n active : Nat) : Nat :=
  if W / k ≤ 1 then 1 else min n (max (W / k) (4 * n / active))

theorem spare_total (n active : Nat) : active * (4 * n / active) ≤ 4 * n := Nat.mul_div_le (4 * n) active

theorem spare_at_least_rule (W n active : Nat) (hn : 1 ≤ n) (h : 1 < W / k) :
    threads W n ≤ withSpare W n active := by
  unfold threads withSpare
  have h2 : ¬ W / k ≤ 1 := by omega
  simp only [h2, if_false]
  omega

-- (work in µs, threads by the rule, CPU in µs, CPU with all 52 threads)
#eval [200, 1200, 3300, 9300, 51000].map fun W => (W, threads W 52, cpu W (threads W 52), cpu W 52)

end Threads

/-! ## 2. When should the WAL be flushed? (`src/wal.blood`, `lead`)

One flush takes `F`. After it, the `n` sessions it confirmed do their next transaction. If the first
one back flushes at once, the others just miss that flush and wait for the next: a transaction takes
two flushes. If it waits for a time `d`, the `q` sessions that are back by then need only one.

Rounds take `F + d`. Of `n` sessions `q` commit in every round and the others in every second one:

    commits per time = (q + (n - q) / 2) / (F + d) = (n + q) / (2 · (F + d))

The rule: count how soon sessions come back and wait for the `d` that maximizes this. Whoever wants
to flush stops waiting early when everybody is back. A lone session never waits: its own commit is
the one that was expected. After a pause nobody waits either, `d` counts from the last flush. -/
namespace GroupCommit

/-- measured: one fdatasync, in µs. -/
def F : Nat := 3500 -- before section 11 made it 1200; the server measures it while running

/-- Waiting for `d` beats flushing at once exactly if the share of sessions that are back, `q / n`,
exceeds the share `d / F` of a flush that it costs. (Both rates multiplied by 2F(F+d).) -/
theorem wait_pays_iff (F n q d : Nat) :
    n * (F + d) < (n + q) * F ↔ n * d < q * F := by
  have e1 : n * (F + d) = n * F + n * d := Nat.mul_add n F d
  have e2 : (n + q) * F = n * F + q * F := Nat.add_mul n q F
  omega

/-- So waiting longer than one flush can never pay. -/
theorem never_beyond_one_flush (F n q d : Nat) (hq : q ≤ n) (h : n * d < q * F) : d < F := by
  have h1 : q * F ≤ n * F := Nat.mul_le_mul_right F hq
  exact Nat.lt_of_mul_lt_mul_left (Nat.lt_of_lt_of_le h h1)

/-- One candidate: wait `d`, then `q` of `n` are back. -/
structure Choice where
  d : Nat
  q : Nat

/-- `a` commits at least as fast as `b`. -/
def atLeast (F n : Nat) (a b : Choice) : Prop := (n + b.q) * (F + a.d) ≤ (n + a.q) * (F + b.d)

instance (F n : Nat) (a b : Choice) : Decidable (atLeast F n a b) :=
  inferInstanceAs (Decidable (_ ≤ _))

/-- Best of all candidates, starting with "do not wait". -/
def best (F n : Nat) (cs : List Choice) : Choice :=
  cs.foldl (fun b c => if atLeast F n b c then b else c) ⟨0, 0⟩

theorem atLeast_trans (F n : Nat) (hF : 0 < F) (a b c : Choice)
    (h1 : atLeast F n a b) (h2 : atLeast F n b c) : atLeast F n a c := by
  unfold atLeast at *
  have hb : 0 < F + b.d := by omega
  apply Nat.le_of_mul_le_mul_right _ hb
  calc (n + c.q) * (F + a.d) * (F + b.d)
      = (n + c.q) * (F + b.d) * (F + a.d) := by grind
    _ ≤ (n + b.q) * (F + c.d) * (F + a.d) := Nat.mul_le_mul_right _ h2
    _ = (n + b.q) * (F + a.d) * (F + c.d) := by grind
    _ ≤ (n + a.q) * (F + b.d) * (F + c.d) := Nat.mul_le_mul_right _ h1
    _ = (n + a.q) * (F + c.d) * (F + b.d) := by grind

theorem best_fold (F n : Nat) (hF : 0 < F) (cs : List Choice) (b0 : Choice) :
    let r := cs.foldl (fun b c => if atLeast F n b c then b else c) b0
    atLeast F n r b0 ∧ ∀ c ∈ cs, atLeast F n r c := by
  induction cs generalizing b0 with
  | nil => simp [atLeast]
  | cons c cs ih =>
    simp only [List.foldl_cons]
    split
    · rename_i h
      have ⟨h1, h2⟩ := ih b0
      refine ⟨h1, ?_⟩
      intro x hx
      cases List.mem_cons.mp hx with
      | inl e => subst e; exact atLeast_trans F n hF _ _ _ h1 h
      | inr m => exact h2 x m
    · rename_i h
      have ⟨h1, h2⟩ := ih c
      have hc : atLeast F n c b0 := by unfold atLeast at *; omega
      refine ⟨atLeast_trans F n hF _ _ _ h1 hc, ?_⟩
      intro x hx
      cases List.mem_cons.mp hx with
      | inl e => subst e; exact h1
      | inr m => exact h2 x m

/-- The chosen time is at least as good as not waiting and as every other candidate, whatever the
return times look like. The first version, a fixed `d`, did not have this property: with 64
sessions many came back after it, and the rate fell by a fifth. -/
theorem best_is_best (F n : Nat) (hF : 0 < F) (cs : List Choice) :
    atLeast F n (best F n cs) ⟨0, 0⟩ ∧ ∀ c ∈ cs, atLeast F n (best F n cs) c :=
  best_fold F n hF cs ⟨0, 0⟩

/-- The model treats sessions as independent. If they change the same rows, running all at once makes
them wait for each other (measured: 3 to 6 % fewer commits), so waiting has to promise a gain of at
least an eighth. The choice is still never worse than not waiting. -/
def bestWithMargin (F n : Nat) (cs : List Choice) : Choice :=
  let b := best F n cs
  if 9 * (n * (F + b.d)) < 8 * ((n + b.q) * F) then b else ⟨0, 0⟩

theorem margin_not_worse (F n : Nat) (hF : 0 < F) (cs : List Choice) :
    atLeast F n (bestWithMargin F n cs) ⟨0, 0⟩ := by
  unfold bestWithMargin
  simp only
  split
  · exact (best_is_best F n hF cs).1
  · simp [atLeast]

/-- Candidates as the server has them: 32 steps up to one flush, `returns` are the times measured. -/
def candidates (F : Nat) (returns : List Nat) : List Choice :=
  (List.range 32).map fun i =>
    let d := (i + 1) * F / 32
    ⟨d, (returns.filter (· ≤ d)).length⟩

/-- Closed loop of `c` sessions, stepped flush by flush: commits confirmed in 10 s.
`back i n` is the time session `i` needs for its `n`-th transaction. -/
partial def simulate (c F d : Nat) (back : Nat → Nat → Nat) : Nat := Id.run do
  let mut ready := (Array.range c).map fun i => back i 0
  let mut inLast := Array.replicate c false
  let mut now := 0
  let mut done := 0
  let mut round := 1
  while now < 10_000_000 do
    let start := max now (ready.foldl min (ready[0]!))
    -- Wait for the sessions the last flush confirmed, but at most until `now + d`.
    let mut last := start
    for i in [0:c] do
      if inLast[i]! then last := max last ready[i]!
    let flush := min last (max start (now + d))
    let finish := flush + F
    for i in [0:c] do
      if ready[i]! ≤ flush then
        ready := ready.set! i (finish + back i round)
        inLast := inLast.set! i true
        done := done + 1
      else
        inLast := inLast.set! i false
    now := finish
    round := round + 1
  return done

/-- measured: a pgbench transaction needs 0.4 ms and more between two commits; the more sessions
compete for the processors, the wider the times spread. -/
def back (spread i n : Nat) : Nat := 400 + (i * 7919 + n * 104729) % spread

def limitFor (c spread : Nat) : Nat :=
  let returns := (List.range 1000).map fun i => back spread i i
  (bestWithMargin F 1000 (candidates F returns)).d * min c 1

-- (sessions, spread of the return times, commits per second: at once, fixed 5F/12, best d; best d)
#eval [(1, 1000), (4, 1000), (16, 1000), (32, 1500), (64, 2500), (64, 4000), (64, 9000)].map fun (c, sp) =>
  (c, sp, simulate c F 0 (back sp) / 10, simulate c F (5 * F / 12) (back sp) / 10,
   simulate c F (limitFor c sp) (back sp) / 10, limitFor c sp)

end GroupCommit

/-! ## 3. How much memory does the primary key need? (`src/index.blood`, `IntHashIndex`)

An entry takes 9 bytes: 1 control byte, 4 bytes key, 4 bytes position. So far the number of slots
was a power of two at most 3/4 full, which leaves between 1/4 and 5/8 of them empty. -/
namespace HashIndex

partial def pow2Slots (n : Nat) (cap : Nat := 16) : Nat :=
  if 4 * n < 3 * cap then cap else pow2Slots n (2 * cap)

/-- New: any number of slots, at most 7/8 full. -/
def slots (n : Nat) : Nat := n + n / 7 + 1

/-- The start slot used the low bits of the hash, and so does the choice among the 64 shards of a
table. Inside one shard all keys therefore started at slots with the same remainder modulo 64:
only one slot in 64 was ever a start, and the keys piled up behind it. -/
theorem old_starts_collide (h h' j : Nat) (same_shard : h % 64 = h' % 64) :
    (h % (64 * 2 ^ j)) % 64 = (h' % (64 * 2 ^ j)) % 64 := by
  rw [Nat.mod_mul_right_mod, Nat.mod_mul_right_mod]; exact same_shard

/-- `slots n` is enough for `n` entries without another rebuild, and one slot always stays empty,
which ends every unsuccessful search. -/
theorem slots_load (n : Nat) : 8 * n ≤ 7 * slots n ∧ n < slots n := by
  unfold slots; omega

theorem slots_bytes (n : Nat) : 7 * (9 * slots n) ≤ 72 * n + 63 := by
  unfold slots; omega

/-- Without a power of two the start slot is `h * cap / 2^32` for a 32-bit hash: always in range,
and no division is needed. -/
theorem start_in_range (h cap : Nat) (hh : h < 2 ^ 32) (hc : 0 < cap) :
    h * cap / 2 ^ 32 < cap := by
  apply Nat.div_lt_of_lt_mul
  exact Nat.mul_lt_mul_of_pos_right hh hc

/-- The product fits into 64 bits. -/
theorem start_no_overflow (h cap : Nat) (hh : h < 2 ^ 32) (hc : cap ≤ 2 ^ 32) :
    h * cap < 2 ^ 64 := by
  have h1 : h * cap ≤ h * 2 ^ 32 := Nat.mul_le_mul_left h hc
  have h2 : h * 2 ^ 32 < 2 ^ 32 * 2 ^ 32 := Nat.mul_lt_mul_of_pos_right hh (by decide)
  have h3 : (2 : Nat) ^ 32 * 2 ^ 32 = 2 ^ 64 := by decide
  omega

/-- Every slot is reached by about the same number of hashes: at most one more than 2^32 / cap. -/
theorem start_monotone (h h' cap : Nat) (hle : h ≤ h') : h * cap / 2 ^ 32 ≤ h' * cap / 2 ^ 32 :=
  Nat.div_le_div_right (Nat.mul_le_mul_right cap hle)

/-- Growing by a quarter: after a rebuild at 7/8 load there is room for 1/5 more entries, so each
insert pays for at most five moves. -/
theorem growth_room (cap : Nat) :
    let full := 7 * cap / 8
    let bigger := cap + cap / 4
    full ≤ 5 * (7 * bigger / 8 - full) + 10 := by
  intro full bigger
  omega

/-- Expected probes with linear probing at load a (Knuth): hit ½(1+1/(1-a)), miss ½(1+1/(1-a)²). -/
def probes (a : Float) : Float × Float := (0.5 * (1 + 1 / (1 - a)), 0.5 * (1 + 1 / ((1 - a) * (1 - a))))

/-- Average probes of a successful search for `n` keys (xorshift hashes, one shard) by simulation. -/
def meanProbes (n cap : Nat) (start : UInt64 → Nat) : Float := Id.run do
  let mut used := Array.replicate cap false
  let mut total := 0
  let mut x : UInt64 := 88172645463325252
  for _ in [0:n] do
    x := x ^^^ (x <<< 13); x := x ^^^ (x >>> 7); x := x ^^^ (x <<< 17)
    -- One shard: the low 6 bits are always the same.
    let mut pos := start ((x >>> 6 <<< 6) ||| 5)
    total := total + 1
    while used[pos]! do
      pos := (pos + 1) % cap
      total := total + 1
    used := used.set! pos true
  return total.toFloat / n.toFloat

-- 15 625 keys per shard (one million rows): probes before (low bits) and after (high bits, 7/8 full)
#eval (meanProbes 15625 (pow2Slots 15625) (fun h => h.toNat % pow2Slots 15625),
       meanProbes 15625 (slots 15625) (fun h => (h >>> 32).toNat * slots 15625 / 2 ^ 32))

-- rows per shard, bytes per row before and after
#eval [1000, 1600, 15625, 24000, 156250].map fun n =>
  (n, (9 * pow2Slots n).toFloat / n.toFloat, (9 * slots n).toFloat / n.toFloat)
#eval (probes 0.477, probes 0.75, probes 0.875)

end HashIndex

/-! ## 4. How full are the leaves of an ordered index? (`src/index.blood`, `BPlusTree`)

Serial numbers and timestamps arrive in ascending order. A leaf holds `2m` entries and is split when
one more arrives. `asc` tracks the size of the last leaf and the sizes of the finished ones. -/
namespace BTree

/-- Insert a new largest key; `keep` entries stay in the left leaf when a full leaf is split. -/
def step (cap keep : Nat) (s : Nat × List Nat) : Nat × List Nat :=
  if s.1 < cap then (s.1 + 1, s.2) else (cap + 1 - keep, keep :: s.2)

def asc (cap keep : Nat) : Nat → Nat × List Nat
  | 0 => (0, [])
  | n + 1 => step cap keep (asc cap keep n)

/-- All finished leaves keep exactly `keep` entries for ever: nothing is inserted there again. -/
theorem finished_leaves (cap keep n : Nat) : ∀ x ∈ (asc cap keep n).2, x = keep := by
  induction n with
  | zero => simp [asc]
  | succ n ih =>
    simp only [asc, step]
    split
    · exact ih
    · intro x hx
      simp only [List.mem_cons] at hx
      cases hx with
      | inl h => exact h
      | inr h => exact ih x h

/-- No entry is lost, whatever the split point, as long as the new leaf gets one and keeps one. -/
theorem entries (cap keep n : Nat) (h1 : 1 ≤ keep) (h : keep ≤ cap) :
    (asc cap keep n).1 + (asc cap keep n).2.sum = n := by
  induction n with
  | zero => simp [asc]
  | succ n ih =>
    simp only [asc, step]
    split
    · simp only; omega
    · simp only [List.sum_cons]
      have : (asc cap keep n).1 ≤ cap := by
        clear ih
        induction n with
        | zero => simp [asc]
        | succ n ih =>
          simp only [asc, step]
          split
          · simp only; omega
          · simp only; omega
      omega

-- leaves for 200 000 ascending keys: split in the middle, split at the end
#eval ((asc 64 32 200000).2.length + 1, (asc 64 64 200000).2.length + 1)

end BTree

/-! ## 5. How often should a checkpoint be written? (`src/persist.blood`, `checkpoint_due`)

A checkpoint writes the whole database of `C` bytes. It is due after `max M C` bytes of WAL. -/
namespace Checkpoint

/-- Checkpoints never write more than the WAL did, so everything is written at most twice. -/
theorem written_at_most_twice (C M wal n : Nat) (h : n * max M C ≤ wal) : n * C ≤ wal :=
  Nat.le_trans (Nat.mul_le_mul_left n (Nat.le_max_right M C)) h

end Checkpoint

/-! ## 6. Grouping with many groups (`src/query.blood`, `group_threads`)

Every thread collects its own groups; afterwards they are combined. A group that `p` threads have
seen is combined `p` times, and each time its memory moves from one processor to another, which
costs `c`. With `g` groups among `N` rows and `W` µs of work:

    time p = W / p + c · min N (p · g)        (one thread has nothing to combine) -/
namespace Grouping

/-- measured: combining one partial group, in ns. -/
def c : Nat := 550

def time (W N g p : Nat) : Nat :=
  if p ≤ 1 then W else W / p + c * min N (p * g) / 1000

/-- Best number of threads by trying all. -/
def bestThreads (W N g n : Nat) : Nat :=
  (List.range n).foldl (fun b i => if time W N g (i + 1) < time W N g b then i + 1 else b) 1

/-- While no group is seen by only one thread, `time` has the form W/p + K·p. If p₀ satisfies
W = K · p₀² it is the best choice: for every p, W/p + K·p ≥ W/p₀ + K·p₀ = 2·K·p₀ (times p). -/
theorem square_root_rule (K p p0 : Nat) : 2 * (K * p0) * p ≤ K * (p0 * p0) + K * p * p := by
  have h : 2 * p0 * p ≤ p0 * p0 + p * p := by
    rcases Nat.le_total p0 p with h | h
    · obtain ⟨d, rfl⟩ := Nat.exists_eq_add_of_le h
      have e : p0 * p0 + (p0 + d) * (p0 + d) = 2 * p0 * (p0 + d) + d * d := by grind
      omega
    · obtain ⟨d, rfl⟩ := Nat.exists_eq_add_of_le h
      have e : (p + d) * (p + d) + p * p = 2 * (p + d) * p + d * d := by grind
      omega
  have h2 := Nat.mul_le_mul_left K h
  have e1 : K * (2 * p0 * p) = 2 * (K * p0) * p := by grind
  have e2 : K * (p0 * p0 + p * p) = K * (p0 * p0) + K * p * p := by grind
  omega

/-- The number of groups is not known in advance. A sample of `r` rows with `d` different keys
suggests g = d·r/(r-d); if all keys differ, every row may be its own group. -/
def estimate (N r d : Nat) : Nat := if r ≤ d then N else min N (d * r / (r - d))

theorem estimate_at_least_seen (N r d : Nat) (h : d ≤ N) : d ≤ estimate N r d := by
  unfold estimate
  split
  · exact h
  · rename_i hlt
    have hpos : 0 < r - d := by omega
    have h1 : d ≤ d * r / (r - d) := by
      rw [Nat.le_div_iff_mul_le hpos]
      exact Nat.mul_le_mul_left d (Nat.sub_le r d)
    omega

-- GROUP BY uid on 200 000 rows with 5 000 groups, 47.6 ms of work. Threads and time in µs;
-- measured: 1 → 47 650, 2 → 31 550, 4 → 21 350, 8 → 32 080, 16 → 45 430, 32 → 58 260, 52 → 78 910
#eval [1, 2, 4, 8, 16, 32, 52].map fun p => (p, time 47650 200000 5000 p)
-- best threads: 5 000 groups, 7 groups, all different, and with the estimate from a sample
#eval (bestThreads 47650 200000 5000 52, bestThreads 51000 200000 7 52, bestThreads 60000 200000 200000 52,
       estimate 200000 1024 925, bestThreads 47650 200000 (estimate 200000 1024 925) 52)

end Grouping

/-! ## 7. Where do more processors not help? (`src/exec_select.blood`)

Part of a query runs on one thread: `S`. The rest, `W`, is shared by `p` threads (Amdahl). -/
namespace Serial

def time (S W p : Nat) : Nat := S + W / p

/-- However many processors: the serial part stays. -/
theorem serial_stays (S W p : Nat) : S ≤ time S W p := Nat.le_add_right S (W / p)

/-- Work moved from the serial part into the scan never makes a query slower … -/
theorem moving_helps (S W p x : Nat) (hx : x ≤ S) (hp : 1 ≤ p) :
    time (S - x) (W + x) p ≤ time S W p := by
  unfold time
  have h : (W + x) / p ≤ W / p + x := by
    have hpos : 0 < p := by omega
    have h1 : W + x ≤ W + x * p := Nat.add_le_add_left (Nat.le_mul_of_pos_right x hpos) W
    calc (W + x) / p ≤ (W + x * p) / p := Nat.div_le_div_right h1
      _ = W / p + x := Nat.add_mul_div_right W x hpos
  omega

-- measured in µs on 200 000 rows: (total, scan alone) → share of the time that is serial, in percent,
-- and the best possible time if all of it ran on 16 processors
#eval [("rows of a subquery", 14000, 2100), ("SELECT DISTINCT", 138000, 8700)].map
  fun ((name, total, scan) : String × Nat × Nat) =>
    (name, 100 * (total - scan) / total, time 0 (scan * 16 + (total - scan)) 16)

end Serial

/-! ## 8. What does an index have to store? (`src/storage.blood`, `key_word`; `src/index.blood`, `BTreeLeaf`)

An index keeps one 64-bit word per column instead of the value. The word may lose information, but it
never decreases when the value grows. That is enough: a range of values lies within the range of its
words, and rows that do not belong there are dropped when the row itself is read. -/
namespace Keys

/-- Reading the entries from `f lo` to `f hi` misses no value between `lo` and `hi`, whatever `f` loses. -/
theorem range_complete (f : Int → Int) (mono : ∀ a b, a ≤ b → f a ≤ f b) (lo hi v : Int)
    (h1 : lo ≤ v) (h2 : v ≤ hi) : f lo ≤ f v ∧ f v ≤ f hi := ⟨mono _ _ h1, mono _ _ h2⟩

/-- numeric(p, s) becomes a whole number of units of 10^-s, rounded down: this never decreases. -/
theorem round_down_mono (a b n : Int) (hn : 0 < n) (h : a ≤ b) : a / n ≤ b / n := Int.ediv_le_ediv hn h

/-- A text becomes its first four bytes `p`, followed by 32 bits `x` of its hash. -/
def text (p x : Nat) : Nat := p * 2 ^ 32 + x

/-- Entries are in the order of the first four bytes … -/
theorem text_order (p q x y : Nat) (hx : x < 2 ^ 32) (h : text p x ≤ text q y) (hy : y < 2 ^ 32) : p ≤ q := by
  unfold text at h; omega

/-- … and equal words mean the same start and the same hash, so equality finds hardly anything else. -/
theorem text_equal (p q x y : Nat) (hx : x < 2 ^ 32) (hy : y < 2 ^ 32) (h : text p x = text q y) : p = q ∧ x = y := by
  unfold text at h; omega

/-- A leaf stores 32-bit distances from `lo - room` when its words span at most 2^32 - 1. With half of
what is left as `room` all of them fit, and later keys up to `room` further out on both sides as well. -/
theorem leaf_fits (lo hi k room : Int) (_span : hi - lo ≤ 2 ^ 32 - 1) (hr : room = (2 ^ 32 - 1 - (hi - lo)) / 2)
    (h1 : lo - room ≤ k) (h2 : k ≤ hi + room) : 0 ≤ k - (lo - room) ∧ k - (lo - room) ≤ 2 ^ 32 - 1 := by
  omega

/-- A row id takes 32 bits: 64 shards with up to 2^26 rows each. -/
theorem row_fits (shard row : Nat) (hs : shard < 64) (hr : row < 2 ^ 26) :
    shard * 2 ^ 26 + row < 2 ^ 32 ∧ (shard * 2 ^ 26 + row) / 2 ^ 26 = shard ∧ (shard * 2 ^ 26 + row) % 2 ^ 26 = row := by
  omega

/-- Bytes per entry of a full leaf with `cap` entries, times 100: before 8 per word and 8 per row id, now
4 and 4, plus the leaf itself. -/
def bytes (word cap leaf : Nat) (words : Nat) : Nat := 100 * ((words + 1) * word * cap + leaf) / cap

-- one and two columns, before (64 entries) and now (128 entries)
#eval [1, 2].map fun w => (w, bytes 8 64 56 w, bytes 4 128 72 w)

end Keys

/-! ## 9. Reading the best rows in order (`src/query.blood`, `ordered_rows`, `first_window`)

ORDER BY … LIMIT k through an index: read the first `m` entries, drop what the other conditions reject,
and start again with four times as many if fewer than k rows are left. -/
namespace Ordered

/-- Nothing better is missing: unread entries come at the last read word `e` or behind it, so every row
that was found before `e` beats all of them. -/
theorem nothing_missing (found unread : List Int) (e : Int) (hf : ∀ r ∈ found, r < e) (hu : ∀ u ∈ unread, e ≤ u) :
    ∀ r ∈ found, ∀ u ∈ unread, r < u := by
  intro r hr u hu'
  have := hf r hr
  have := hu u hu'
  omega

/-- Entries read in all rounds together when the last one reads m · 4^n. -/
def total (m : Nat) : Nat → Nat
  | 0 => m
  | n + 1 => total m n + m * 4 ^ (n + 1)

/-- Starting again costs at most a third more than having known the right number at once. -/
theorem restarts_cheap (m n : Nat) : 3 * total m n ≤ 4 * (m * 4 ^ n) := by
  induction n with
  | zero => simp [total]; omega
  | succ n ih =>
    have e : m * 4 ^ (n + 1) = 4 * (m * 4 ^ n) := by rw [Nat.pow_succ]; grind
    unfold total
    omega

/-- If no round brings enough rows, reading stops at a 32nd of the table and a scan follows. So the
attempt reads at most a 24th of the rows in vain. -/
theorem attempt_bounded (m n rows : Nat) (h : m * 4 ^ n ≤ rows / 32) : 24 * total m n ≤ rows := by
  have := restarts_cheap m n
  omega

/-- Without an index, for a column stored in order: rows are spread over 64 shards by a hash, so the
`k/32 + 3` best of one shard mark a window that holds about 64 times as many, at least twice k. -/
theorem window_enough (k : Nat) : 2 * k + 128 ≤ (k / 32 + 3) * 64 := by omega

/-- Chance that the window is too small anyway, for k rows and the `r`-th best of shard 0: fewer than
k - r of the rows before it fell on the other 63 shards. Poisson with the mean 64·r, one minus this. -/
def missed (k : Nat) : Float := Id.run do
  let r := k / 32 + 3
  -- Rows before the r-th one of shard 0 follow a negative binomial distribution with p = 1/64.
  let p : Float := 1 / 64
  let mut prob : Float := p ^ r.toFloat
  let mut sum : Float := 0
  for i in [0 : k - r] do
    sum := sum + prob
    prob := prob * (1 - p) * ((i + r).toFloat / (i + 1).toFloat)
  return sum

-- how often a second try is needed for LIMIT 10, 20, 100, 1000
#eval [10, 20, 100, 1000].map fun k => (k, missed k)

end Ordered

/-! ## 10. Many groups: sort the rows by key first (`src/query.blood`, `scan_split`)

If each of p threads collects its own groups, nearly every group exists p times and all copies have to be
combined (section 6). With many groups it is cheaper to hand every row to the thread that owns its key:
then no group exists twice. -/
namespace Split

/-- measured, in ns: reading the key of a row and noting its owner; combining one group (section 6). -/
def h : Nat := 60
def c : Nat := 550

def combine (W N g p : Nat) : Nat := W / p + c * min N (p * g)
def split (W N p : Nat) : Nat := (W + h * N) / p

/-- With enough groups splitting wins on any number of threads, and the more threads the clearer. -/
theorem split_wins (W N g p : Nat) (hp : 1 ≤ p) (hN : h * N ≤ c * min N (p * g)) : split W N p ≤ combine W N g p := by
  unfold split combine
  have hpos : 0 < p := by omega
  have h1 : W + h * N ≤ W + (h * N) * p := Nat.add_le_add_left (Nat.le_mul_of_pos_right _ hpos) W
  calc (W + h * N) / p ≤ (W + (h * N) * p) / p := Nat.div_le_div_right h1
    _ = W / p + h * N := Nat.add_mul_div_right W (h * N) hpos
    _ ≤ _ := by omega

/-- The rule: at least 7 of 8 rows of a sample brought a new key. With the estimate of section 6 that
means at least 7 times as many groups as sampled rows, more than enough for all threads. -/
theorem rule_means_many (r d : Nat) (hd : d < r) (rule : 7 * r ≤ 8 * d) : 7 * d ≤ d * r / (r - d) := by
  have hpos : 0 < r - d := by omega
  rw [Nat.le_div_iff_mul_le hpos]
  have h1 : 7 * (r - d) ≤ d := by omega
  have h2 : 7 * d * (r - d) = d * (7 * (r - d)) := by grind
  rw [h2]
  exact Nat.mul_le_mul_left d (by omega)

-- 300 000 rows, 15 000 groups, 60 ms of work: µs with 4, 16 and 52 threads for both ways
#eval [4, 16, 52].map fun p => (p, combine 60_000_000 300_000 15_000 p / 1000, split 60_000_000 300_000 p / 1000)

end Split

/-! ## 11. Zeros ahead of the WAL (`src/wal.blood`, `WalFdCell.write`)

A commit that makes the file longer needs the data, the new file size in the journal of the file system,
and a commit record for that. A commit that overwrites zeros only needs the data. -/
namespace Ahead

/-- measured, in µs: fdatasync of a small batch behind the end of the file, and into zeros. -/
def grow : Nat := 3500
def inside : Nat := 1200
/-- measured: bytes written per µs. -/
def speed : Nat := 120

def roomMin : Nat := 65536
def roomMax : Nat := 1048576
def bigBatch : Nat := 262144

/-- Zeros appended when the records end at `e`: as many again, within the two limits. -/
def room (e : Nat) : Nat := max roomMin (min e roomMax)

structure File where
  records : Nat
  size : Nat
  zeros : Nat

/-- One flushed batch of `n` bytes. -/
def flush (f : File) (n : Nat) : File :=
  if f.records + n ≤ f.size then { f with records := f.records + n }
  else { records := f.records + n, size := f.records + n + room f.records, zeros := f.zeros + room f.records }

def after : List Nat → File := List.foldl flush { records := 0, size := 0, zeros := 0 }

theorem invariant (batches : List Nat) : ∀ f : File, f.zeros ≤ f.size → f.size ≤ 2 * f.records + roomMin →
    (batches.foldl flush f).zeros ≤ (batches.foldl flush f).size ∧
    (batches.foldl flush f).size ≤ 2 * (batches.foldl flush f).records + roomMin := by
  induction batches with
  | nil => intro f h1 h2; exact ⟨h1, h2⟩
  | cons n rest ih =>
    intro f h1 h2
    apply ih
    · unfold flush; split
      · exact h1
      · simp only; omega
    · unfold flush room; split
      · simp only; omega
      · simp only [roomMin, roomMax] at *; omega

/-- Whatever the batches: at most two bytes of zeros per byte of records, plus 64 kB. In long files,
where each step is 1 MB, it is one. -/
theorem zeros_bounded (batches : List Nat) : (after batches).zeros ≤ 2 * (after batches).records + roomMin := by
  have := invariant batches { records := 0, size := 0, zeros := 0 } (Nat.le_refl 0) (by simp)
  unfold after
  omega

/-- Writing `n` bytes twice takes less time than the saved disk accesses, up to the limit for batches. -/
theorem worth_it (n : Nat) (hn : n ≤ bigBatch) : n / speed ≤ grow - inside := by
  unfold bigBatch speed grow inside at *; omega

-- commits per second of one session that needs 250 µs between two commits: before, now
#eval (1_000_000 / (grow + 250), 1_000_000 / (inside + 250))
-- zeros per 100 bytes of records after 100, 10 000 and 200 000 commits of 300 bytes
#eval [100, 10_000, 200_000].map fun n =>
  let f := after (List.replicate n 300); (n, 100 * f.zeros / f.records)

end Ahead
