"""SMT obligations for the queue, history, reducer, and publication models.

Run with Python and z3-solver. Every proof checks that its assumptions are
satisfiable and that the negation of the postcondition is unsatisfiable.
"""

from z3 import (And, Array, BitVec, BitVecs, Bool, Distinct, Extract, Float64, FPVal, If,
                Implies, Ints, IntSort, LShR, Not, Or, RNE, Reals, Solver, Store,
                ULE, ULT, ZeroExt, fpToReal, fpUnsignedToFP, sat, unsat)


counts = {False: 0, True: 0}


def check(name, assumptions, conclusion, *, witness=False):
    solver = Solver()
    solver.set(timeout=10_000)
    solver.add(*assumptions)
    if solver.check() != sat:
        raise AssertionError(f"{name} has inconsistent or undecidable assumptions")
    solver.add(Not(conclusion))
    result = solver.check()
    if result != (sat if witness else unsat):
        raise AssertionError(f"{name}: {solver.model() if result == sat else result}")
    counts[witness] += 1
    print("COUNTEREXAMPLE" if witness else "PROVED", name, solver.model() if witness else "")


# The queue uses (Reverse(priority), ticket), with distinct, non-wrapping tickets.
def before(p, t, q, u):
    return Or(p > q, And(p == q, t < u))


p, t, q, u, r, v = Ints("p t q u r v")
check("total order for distinct tickets", [t != u], before(p, t, q, u) != before(q, u, p, t))
check("ordered neighbours survive removal", [before(p, t, q, u), before(q, u, r, v)], before(p, t, r, v))
check("FIFO at equal priority", [p == q, t < u], before(p, t, q, u))
check("promotion cannot move a task backwards", [before(p, t, q, u), r >= p], before(r, t, q, u))
check("old head survives another promotion", [0 <= q, t == 0, u == 1, before(p, t, q, u), r > p],
      before(p, t, r, u), witness=True)

# SQLite compares equal-size BLOBs byte by byte. Compare the most significant
# unequal byte with unsigned 64-bit comparison for *all* pairs of priorities.
left, right = BitVecs("left right", 64)
less = False
for bit in range(0, 64, 8):
    lhs, rhs = (Extract(bit + 7, bit, value) for value in (left, right))
    less = If(lhs == rhs, less, ULT(lhs, rhs))
check("big-endian SQLite priority order", [], less == ULT(left, right))
check("signed ordering agrees with u64", [left == 0], (left < right) == ULT(left, right), witness=True)
check("unchecked promotion is strictly increasing", [], ULT(left, left + 1), witness=True)
check("checked promotion outranks the queue", [left != 2**64 - 1, Not(ULT(left, right))],
      ULT(right, left + 1))

# The runner read the prior priority before a promotion and now has a new
# stage. Saving that stage must not copy the stale priority into any observer.
initial_priority, promoted_priority, old_stage, stage = Ints("initial_priority promoted_priority old_stage stage")
promoted = Bool("promoted")
runner_first = Bool("runner_first")
queued = [0 <= initial_priority, initial_priority < promoted_priority,
          promoted_priority < 2**64, old_stage != stage]
check("an old runner snapshot retains a concurrent promotion", queued,
      initial_priority == promoted_priority, witness=True)
at_save = If(And(promoted, Not(runner_first)), promoted_priority, initial_priority)
final_priority = If(And(promoted, runner_first), promoted_priority, at_save)
check("preserving priority at runner commit handles either interleaving", queued,
      final_priority == If(promoted, promoted_priority, initial_priority))

# A stopped compression uses the old encoder. Publication must change both
# the retry plan and its stage together. Model one observation between writes.
observation, plan_write, stage_write = Ints("observation plan_write stage_write")
has_source = Bool("has_source")
cpu = observation >= plan_write
# 0 = stopped, 1 = queued, 2 = waiting for processing
observed_stage = If(observation < stage_write, 0, If(has_source, 2, 1))
coherent = And(cpu == (observed_stage != 0), (observed_stage == 2) == And(cpu, has_source))
check("two publications hide the stopped task with its new encoder", [plan_write < stage_write],
      coherent, witness=True)
check("one publication changes the retry plan and stage together", [plan_write == stage_write],
      coherent)

# A metadata subprocess can only start with a positive remaining budget.
# Work includes elapsed time spent outside the backoff, such as writing logs.
budget, work1, work2 = Reals("budget work1 work2")
retry_budget = [budget > 0, work1 >= 0, work2 >= 0]


def wait_budget(remaining, delay):
    return If(remaining <= 0, 0, If(remaining < delay, remaining, delay))


wait1 = wait_budget(budget - work1, 1)
wait2 = wait_budget(budget - work1 - wait1 - work2, 3)
check("uncapped retry delay respects the remaining timeout", [*retry_budget, work1 < budget],
      work1 + 1 <= budget, witness=True)
check("backoff consumes at most four seconds and never exceeds the budget", retry_budget,
      And(0 <= wait1, 0 <= wait2, wait1 + wait2 <= 4, wait1 + wait2 <= budget))
check("starting a third timed attempt requires both full delays",
      [*retry_budget, budget > work1 + wait1 + work2 + wait2],
      And(wait1 == 1, wait2 == 3, budget > work1 + work2 + 4))

capacity, free, held, n = Ints("capacity free held n")
balance = [free >= 0, held >= 0, free + held == capacity, n > 0]
for action, delta, guard in [("acquire", n, n <= free), ("release", -n, n <= held)]:
    check(action + " conserves slots", [*balance, guard],
          And(free - delta >= 0, held + delta >= 0, free - delta + held + delta == capacity))

# A full-budget job consumes both processor slots. Each of two requests may
# independently observe a different memory sample (or a new manual limit).
cores, ram, manual = Ints("cores ram manual")
overlap = And(cores >= 8, ram >= 8 * 1024**3, manual < cores)
cost = If(overlap, 1, 2)
check("automatic thread mode need not be handled separately", [cores >= 1],
      (manual < cores) == Or(manual == 0, manual < cores))
check("a full-budget job excludes every other processor job", [Not(overlap), n >= 1],
      cost + n > 2)
check("the two-slot processor never holds three jobs", [p >= 1, q >= 1], cost + p + q > 2)

# Each push appends the next revision. Eviction removes a prefix of k entries.
floor, rev, k, i, since, epoch, client = Ints("floor rev k i since epoch client")
valid = [0 <= floor, floor <= rev, floor <= since, since <= rev]
check("retained history length", [*valid, k >= 0, k <= rev - floor + 1],
      And(floor + k <= rev + 1, rev - floor + 1 - k == rev + 1 - (floor + k)))
check("suffix offset is equivalent to filtering", [*valid, 0 <= i, i < rev - floor],
      (floor + i + 1 > since) == (i >= since - floor))
check("numeric revision identifies the history", [*valid, client != epoch, since == rev],
      Implies(And(floor <= since, since <= rev), client == epoch), witness=True)
check("foreign cursor resets even on an equal revision", [*valid, client != epoch],
      Not(And(epoch == client, floor <= since, since <= rev)))
check("legacy single-plan split respects HTTP limit", [n == 1, p == 2**21, q > 0],
      p + q <= 2**21, witness=True)
check("UTF-8 array and envelope fit", [p >= 0, q >= 0, 1 <= n, n <= 1000, p + n <= 2**21 - q + 1],
      q + p + n - 1 <= 2**21)

# HTTP UUID fallback: a big-endian 16-byte input. Only the fixed version
# and variant bits change. This does not assert uniqueness of random samples.
raw = BitVec("raw", 128)
fixed = (15 << 76) | (3 << 62)
request = (raw & ~fixed) | (4 << 76) | (2 << 62)
check("UUID v4 fallback preserves all 122 unconstrained bits", [],
      And(Extract(79, 76, request) == 4, Extract(63, 62, request) == 2,
          (request & ~fixed) == (raw & ~fixed)))

# The catalog is a sequence after the visibility/search predicate. Read at most
# limit+1 elements. Only the extra row enables nextOffset. Offsets outside the
# SQLite row-count domain are clamped before entering the signed SQL interface.
offset, limit, length = Ints("offset limit length")
max_sql = 2**63 - 1
page = [0 <= offset, offset < 2**64, limit > 0, limit < 2**64, 0 <= length, length <= max_sql]
sql_offset = If(offset > max_sql, max_sql, offset)
sql_limit = If(limit >= max_sql, max_sql, limit + 1)
remaining = If(sql_offset >= length, 0, length - sql_offset)
read = If(sql_limit < remaining, sql_limit, remaining)
returned = If(read > limit, limit, read)
check("page contains exactly the requested slice", [*page, i >= 0],
      (i < returned) == And(i < limit, offset + i < length))
check("lookahead is necessary and sufficient", page,
      (read > limit) == (offset + limit < length))
check("next offset advances and fits SQLite", [*page, read > limit],
      And(offset + returned > offset, offset + returned < length, offset + returned < max_sql))
check("unchecked offset cannot invent another page", [*page, limit == 1, length == 1],
      ((offset + limit) % 2**64 < length) == (offset + limit < length), witness=True)

# One task patch replaces a contribution. The total is the sum over a disjoint
# partition (this ID, all other IDs). Speed uses exact arithmetic in this model.
old, new, rest, total = Ints("old new rest total")
check("incremental task totals", [rest >= 0, old >= 0, new >= 0, total == old + rest],
      And(total - old + new == rest + new, total - old + new >= 0))
tasks = Array("tasks", IntSort(), IntSort())
a, b, x, y = Ints("a b x y")
check("coalescing last writes to one field", [],
      Store(Store(tasks, a, x), a, y) == Store(tasks, a, y))
check("patches to distinct IDs commute", [a != b],
      Store(Store(tasks, a, x), b, y) == Store(Store(tasks, b, y), a, x))
check("unconditional draft clearing preserves a later edit", [old > 0, new > 0, old != new],
      0 == new, witness=True)
# Values stand for string identities, including an empty draft and a retry list.
draft_after_reply = If(new == old, x, new)
check("queue reply preserves a later draft", [old != new], draft_after_reply == new)
check("unchanged draft receives the retry list", [old == new], draft_after_reply == x)

# Each row in the in-memory index must project the current task. Model one
# arbitrary observer key b; the empty value covers removal. Both records live
# inside the same SQLite transaction. Failure leaves the old pair in place.
index = Array("index", IntSort(), IntSort())
committed = Bool("committed")
after = If(committed, Store(tasks, a, x), tasks)
updated = If(committed, Store(index, a, x), index)
check("index survives replace, delete and rollback", [tasks[b] == index[b]], after[b] == updated[b])
check("status change may skip index maintenance", [tasks[a] == index[a], committed],
      after[a] == index[a], witness=True)

# SQLite updates only the record on a task_id conflict. Check both identity
# projections and the presence of any one asset across a conversion.
exists, conversion, prior_asset, new_asset = [Bool(s) for s in
    ("exists", "conversion", "prior_asset", "new_asset")]
sql_id = If(exists, old, new)
check("keeping the previous ID only on conversion always suffices", [exists, Not(conversion)],
      If(And(exists, conversion), old, new) == sql_id, witness=True)
stored = If(exists, old, new)
record_id = If(committed, stored, old)
check("the catalog ID survives a replacement or rollback", [exists], record_id == old)
check("a conversion never loses an existing asset", [prior_asset, exists, conversion],
      If(committed, Or(new_asset, And(conversion, prior_asset)), prior_asset))
# The catalog has at most one optional media ID per task key. Zero means
# absent. The owner lookup and the attempted write concern the same key a.
owners = Array("owners", IntSort(), IntSort())
media = Array("media", IntSort(), IntSort())
consistent = Implies(media[i] != 0, owners[i] != 0)
candidate = Store(media, a, x)
published = And(committed, a == b, owners[a] != 0)
committed_media = If(published, candidate, media)
check("publishing without an owner check cannot create an orphan", [consistent, x != 0],
      Implies(candidate[i] != 0, owners[i] != 0), witness=True)
check("publication preserves catalog ownership for any observer key", [consistent],
      Implies(committed_media[i] != 0, owners[i] != 0))
check("missing owners and mismatched task IDs roll back the media row",
      [Or(owners[a] == 0, a != b)], committed_media == media)

# Two overlapping native reads share the command name. Each result is labelled
# by its query (snapshot options, or epoch and revision). Replies for unrelated
# keys are retried only after the outstanding native read has settled.
answers = Array("answers", IntSort(), IntSort())
check("coalescing only identical native reads preserves replies", [],
      If(a == b, answers[a], answers[b]) == answers[b])
check("coalescing every same-command read preserves replies", [a != b],
      answers[a] == answers[b], witness=True)

# With no more arrivals and a responsive host, replaying a stale frame after
# both a current snapshot and a successful suffix read can repeat forever.
foreign = Bool("foreign")
gap = Or(foreign, since > rev + 1)
pending = If(gap, 1, 0)
check("old replay always decreases the unresolved backlog", [foreign, since == rev],
      pending < 1, witness=True)
check("confirmed gap reset removes the replay cycle", [pending > 0],
      If(gap, 0, pending) < pending)

# Visible range uses floor(top / 56), ceil((top + max(56,height)) / 56), overscan 4.
top, height, count = Ints("top height count")


def virtual_range(scroll_top, viewport):
    lo = If(scroll_top / 56 < 4, 0, scroll_top / 56 - 4)
    hi = (scroll_top + viewport + 55) / 56 + 4
    return If(lo > count, count, lo), If(hi > count, count, hi)


start, end = virtual_range(top, height)
check("virtual bounds and overscan", [top >= 0, height >= 56, count >= 0],
      And(0 <= start, start <= end, end <= count, end - start <= (height + 55) / 56 + 9))
check("no visible row omitted", [top >= 0, height >= 56, 0 <= i, i < count,
      i * 56 < top + height, (i + 1) * 56 > top], And(start <= i, i < end))
check("stale scroll position always leaves rows after filtering",
      [count > 0, height == 400, top >= 0], start < end, witness=True)
last_top = If(count * 56 <= height, 0, count * 56 - height)
clamped = If(top <= last_top, top, last_top)
first, stop = virtual_range(clamped, If(height < 56, 56, height))
check("filtered nonempty list immediately renders rows",
      [count > 0, top >= 0, height >= 0], first < stop)
check("filtered items fitting in the viewport are all rendered",
      [count >= 0, top >= 0, count * 56 <= height], And(first == 0, stop == count))

# A cue or chapter is clipped to the intersection of a kept range and
# its original interval. Model exact times; real muxing has codec time bases.
begin, finish, cue_start, cue_end, elapsed = Reals("begin finish cue_start cue_end elapsed")
lo = If(begin > cue_start, begin, cue_start)
hi = If(finish < cue_end, finish, cue_end)
clipped = [0 <= begin, begin < finish, cue_start < cue_end, elapsed >= 0, lo < hi]
out_start, out_end = elapsed + lo - begin, elapsed + hi - begin
check("retimed fragments stay within their kept interval", clipped,
      And(elapsed <= out_start, out_start < out_end, out_end <= elapsed + finish - begin))
check("retiming preserves clipped duration", clipped,
      And(out_end - out_start == hi - lo, out_end - out_start <= cue_end - cue_start))

# Byte budgets assume truncation to a UTF-8 boundary at or before the limit.
stem, suffix, ext = Ints("stem suffix ext")
check("old reserved-name prefix fits", [stem == 240], stem + 1 <= 240, witness=True)
check("reserved-name prefix fits after trimming", [0 <= stem, stem <= 239], stem + 1 <= 240)
check("publication keeps its bounded suffix", [0 <= ext, ext <= 240, 0 <= suffix,
      suffix <= 240 - ext, 0 <= stem, stem <= 240 - suffix - ext], stem + suffix + ext <= 240)

# Model both writers as three ordered steps (write, read, publish). Initial
# state is irrelevant because each writer reads only after its own write.
wa, ra, pa, wb, rb, pb = Ints("wa ra pa wb rb pb")
order = [wa < ra, ra < pa, wb < rb, rb < pb,
         *[And(t >= 0, t < 6) for t in (wa, ra, pa, wb, rb, pb)]]
order.append(Distinct(wa, ra, pa, wb, rb, pb))
database_is_a = wa > wb
last_event_is_a = If(pa > pb, Or(wa > wb, ra < wb), And(wa > wb, rb > wa))
check("independent read/publish steps always match storage", order,
      database_is_a == last_event_is_a, witness=True)
check("serialized settings publication matches storage", [*order, Or(pa < wb, pb < wa)],
      database_is_a == last_event_is_a)

# The cleanup phase is replayable: each available operation clears its own bit.
# A changed destination forbids backup removal. File-system faults and actual
# hashes are tested separately; the model assumes a stable file identity.
staged, backup, valid, removed = [Bool(s) for s in ("staged", "backup", "valid", "removed")]


def cleanup(temp, saved):
    proceed = And(Or(Not(saved), valid), removed)
    return And(temp, Not(proceed)), And(saved, Not(proceed))


once = cleanup(staged, backup)
twice = cleanup(*once)
check("unchanged publication cleanup is idempotent", [], And(once[0] == twice[0], once[1] == twice[1]))
check("changed destination retains the backup", [backup, Not(valid)], once[1])
check("interrupted cleanup can be retried to completion", [valid, removed], Not(Or(*once)))

# For nonnegative per-stream sizes, the first overflowing prefix implies the
# mathematical final sum cannot fit either. No subsequent term can undo it.
check("unsigned byte overflow cannot be repaired by another stream",
      [p >= 0, q >= 0, r >= 0, p + q >= 2**64], p + q + r >= 2**64)
check("checked additions are associative when the total fits",
      [p >= 0, q >= 0, r >= 0, p + q + r < 2**64],
      And(p + q < 2**64, q + r < 2**64, (p + q) + r == p + (q + r)))

# Binary speed units scale by 2^(10 * unit). A 128-bit product holds even
# the largest u64 in EiB. The model here covers unsigned integer inputs.
amount, shift = BitVecs("amount shift", 64)
unit_bits = Or(*(shift == 10 * unit for unit in range(7)))
wide = ZeroExt(64, amount) << ZeroExt(64, shift)
fits = ULE(amount, LShR(2**64 - 1, shift))
check("integer rate scaling accepts exactly the representable positive byte counts", [unit_bits],
      And(amount != 0, fits) == And(wide != 0, Extract(127, 64, wide) == 0))
check("accepted integer rates preserve the original quantity", [unit_bits, fits],
      LShR(amount << shift, shift) == amount)
rounded = fpToReal(fpUnsignedToFP(RNE(), amount, Float64()))
check("parsing integer byte limits through f64 keeps each byte", [amount == 2**53 + 1],
      rounded == 2**53 + 1, witness=True)
# The transport partitions the half-open byte interval [0, total). Prove each
# tier with a constant divisor so Z3 uses exact integer (Presburger) arithmetic.
mib = 1 << 20
total, offset, block, other = Ints("total offset block other")
for lower, upper, width in ((8, 128, 2), (128, 1024, 4), (1024, None, 8)):
    stride = width * mib
    limit = upper * mib - 1 if upper else 65536 * stride
    sizes = [lower * mib <= total, total <= limit]
    blocks = (total + stride - 1) / stride
    start = block * stride
    end = If(start + stride <= total, start + stride, total)
    indices = [*sizes, 0 <= block, block < blocks]
    check(f"{width} MiB offsets, digest table and final byte fit", indices,
          And(blocks <= 65536, start >= 0, start < end, end <= total, end <= 2**39,
              (block + 1) * 32 <= blocks * 32, blocks * 32 + (block + 1) * 4 <= 36 * 65536,
              (block == blocks - 1) == (end == total)))
    check(f"{width} MiB every byte has exactly one owner",
          [*sizes, 0 <= offset, offset < total, block == offset / stride],
          And(0 <= block, block < blocks, start <= offset, offset < end,
              Implies(And(other * stride <= offset, offset < (other + 1) * stride), other == block)))
    check(f"{width} MiB adjacent ranges meet without overlap",
          [*indices, block + 1 < blocks], end == (block + 1) * stride)
    kept, appended = Ints("kept appended")
    check(f"{width} MiB verified prefix and resumed suffix partition the block",
          [*indices, 0 <= kept, kept < end - start, appended == end - start - kept],
          And(start <= start + kept, start + kept < end, appended > 0,
              start + kept + appended == end, kept + appended < 2**32))

# The source directory is fixed by the task, source URLs and formats. Model
# strong validators within that resource and assume collision-free block hashes.
# The digest covers the prefix length as well as its contents. A marked but
# torn write must fail the re-read on restart.
original, current, disk, stamp, new_stamp, digest, file_end = Ints(
    "original current disk stamp new_stamp digest file_end")
marked = Bool("marked")
end, = Ints("block_end")
complete_block = [end > 0, file_end >= 0]
resume = And(stamp == new_stamp, marked, digest == disk, file_end >= end)
same_version = Implies(stamp == new_stamp, original == current)
valid_mark = Implies(marked, digest == original)
check("resume only accepts complete bytes of the current version",
      [*complete_block, same_version, valid_mark, resume], And(file_end >= end, disk == current))
check("a bit flag alone can certify a torn write",
      [*complete_block, same_version, valid_mark, stamp == new_stamp, marked, file_end >= end],
      disk == current, witness=True)
check("equal block lengths imply equal content after a source change",
      [*complete_block, valid_mark, marked, digest == disk, stamp != new_stamp, file_end == end],
      disk == current, witness=True)

lanes, retry, status, server_delay = Ints("lanes retry status server_delay")
reduced = If(status == 429, 1, (lanes + 1) / 2)
check("two tracks share one fixed task budget", [2 <= lanes, lanes <= 8],
      And(1 <= lanes - 1, lanes - 1 + 1 == lanes, (lanes - 1) * 8 + 8 <= 64))
check("retry reduces parallel work or stays at one", [1 <= lanes, lanes <= 8],
      And(reduced >= 1, reduced <= lanes, Implies(lanes > 1, reduced < lanes),
          Implies(status == 429, reduced == 1)))
backoff = If(retry == 0, 1, 3)
delay = If(server_delay > backoff, server_delay, backoff)
check("an admitted retry respects the server delay and the retry budget",
      [retry >= 0, retry < 2, server_delay >= 0, delay <= 60],
      And(retry + 1 <= 2, delay >= server_delay, delay >= 1))
check("a long server wait never becomes a shorter automatic retry",
      [server_delay > 60], delay > 60)

# Exact byte weights, before display rounding. A partial retry may discard
# unverified bytes, so monotonicity is conditional on retaining both prefixes.
video, audio, read_v, read_a, next_v, next_a = Reals("video audio read_v read_a next_v next_a")
prefixes = [video > 0, audio > 0, 0 <= read_v, read_v <= video, 0 <= read_a, read_a <= audio]
check("paired transfer is complete iff both tracks have arrived", prefixes,
      (read_v + read_a == video + audio) == And(read_v == video, read_a == audio))
check("retained prefixes keep aggregate percentage monotone and bounded",
      [*prefixes, read_v <= next_v, next_v <= video, read_a <= next_a, next_a <= audio],
      And(0 <= read_v + read_a, read_v + read_a <= next_v + next_a, next_v + next_a <= video + audio))
check("averaging track percentages gives byte progress",
      [*prefixes, video == 99, audio == 1, read_a == 1, read_v == 0],
      (read_v / video + read_a / audio) / 2 == (read_v + read_a) / (video + audio), witness=True)
check("observed progress can never fall after discarding partial blocks",
      [*prefixes, read_v == video, 0 <= next_v, next_v < read_v, next_a == read_a],
      read_v + read_a <= next_v + next_a, witness=True)

# The browser sums integer bytes/second, including when undoing a prior rate.
# Under this bound JavaScript numbers represent all intermediate integers.
first_rate, second_rate = Ints("first_rate second_rate")
check("stopping two whole-byte rates returns the graph to zero",
      [first_rate >= 0, second_rate >= 0, first_rate + second_rate <= 2**53],
      And(first_rate <= 2**53, first_rate + second_rate - second_rate == first_rate,
          first_rate + second_rate - second_rate - first_rate == 0))
fraction_a, fraction_b = FPVal("0.1", Float64()), FPVal("0.2", Float64())
residual, = Reals("residual_bytes_per_second")
check("fractional aggregate has no residual after both transfers stop",
      [residual == fpToReal(fraction_a + fraction_b - fraction_b - fraction_a)],
      residual == 0, witness=True)

print(f"{counts[False]} proofs, {counts[True]} counterexamples")
