import Pavo.Model

/-!
# Bounded exhaustive check of crash recovery

Every sequence of overlay operations up to a length bound, over three names,
from two starting lower states (a pre-PAVO file; a pre-PAVO file with two
hard-linked names), is turned into log records and written back with each of
several checkpoint policies. A crash is taken after every effect of
writeback, with every durable metadata prefix, every choice of surviving data
per inode, and every durable log length; recovery must then land on an
overlay state between the last fsync and the end of the durable log.
-/

namespace Pavo

inductive Op where
  | create (n : Name)
  | write (n : Name)
  | unlink (n : Name)
  | rename (a b : Name)
  | link (a b : Name)
  | fsync
  /-- A rule change makes an ignored name kept: the file there, changed in
  RAM while ignored, is logged in full under a fresh identity (DESIGN §7). -/
  | adopt (n : Name)
deriving Repr, DecidableEq, Inhabited

structure Overlay where
  spec : Spec
  nextOid : Oid
  nextVal : Nat
  /-- Objects that predate PAVO (their records say `base`). -/
  base : List Oid
  /-- Ignored names: each holds a file whose content (in RAM) is newer than
  its stale lower copy. Other operations leave these names alone. -/
  hidden : List (Name × Nat) := []
deriving Repr, Inhabited

def Overlay.obj (o : Overlay) (oid : Oid) : Obj := { oid, base := o.base.contains oid }

def Overlay.free (o : Overlay) (n : Name) : Bool :=
  (lookup o.spec.names n).isNone && (lookup o.hidden n).isNone

/-- One operation: none if it fails (as the overlay would refuse it, or it
touches an ignored name), else the records it logs and the next state. -/
def Overlay.step (o : Overlay) : Op → Option (List Rec × Overlay)
  | .create n =>
    if !o.free n then none
    else
      let r := Rec.create n (o.obj o.nextOid)
      some ([r], { o with spec := o.spec.apply r, nextOid := o.nextOid + 1 })
  | .write n =>
    match lookup o.spec.names n with
    | none => none
    | some oid =>
      let r := Rec.write n (o.obj oid) o.nextVal
      some ([r], { o with spec := o.spec.apply r, nextVal := o.nextVal + 1 })
  | .unlink n =>
    match lookup o.spec.names n with
    | none => none
    | some oid =>
      let r := Rec.remove n (o.obj oid)
      some ([r], { o with spec := o.spec.apply r })
  | .rename a b =>
    if a == b || (lookup o.hidden b).isSome then none
    else match lookup o.spec.names a with
      | none => none
      | some oid =>
        let rep := lookup o.spec.names b
        -- Renaming over another name of the same file does nothing.
        if rep == some oid then none
        else
          let r := Rec.rename a b (o.obj oid) (rep.map o.obj)
          some ([r], { o with spec := o.spec.apply r })
  | .link a b =>
    if a == b || !o.free b then none
    else match lookup o.spec.names a with
      | some oid =>
        let r := Rec.link a b (o.obj oid)
        some ([r], { o with spec := o.spec.apply r })
      | none => none
  | .fsync => some ([], o)
  | .adopt n =>
    match lookup o.hidden n with
    | none => none
    | some v =>
      let obj := o.obj o.nextOid
      let rs := [Rec.create n obj, Rec.write n obj v]
      some (rs, { o with spec := rs.foldl Spec.apply o.spec, nextOid := o.nextOid + 1,
                         hidden := o.hidden.filter (·.1 != n) })

def allOps : List Op :=
  NAMES.map .create ++ NAMES.map .write ++ NAMES.map .unlink ++
  (NAMES.flatMap fun a => NAMES.map fun b => Op.rename a b) ++
  (NAMES.flatMap fun a => NAMES.map fun b => Op.link a b) ++ [.fsync] ++ NAMES.map .adopt

/-- A starting point: the lower filesystem before PAVO and the overlay's view
of it. -/
structure Start where
  name : String
  lower : Lower
  overlay : Overlay
  /-- Lower names holding stale objects the overlay does not show. -/
  junk : List Name := []

def starts : List Start :=
  [ { name := "one pre-PAVO file"
      lower := { names := [(0, 0)], inodes := [(0, { id := none, data := 7 })], nextIno := 1, marker := 0 }
      overlay := { spec := { names := [(0, 100)], data := [(100, 7)] }, nextOid := 200, nextVal := 1, base := [100] } },
    { name := "a pre-PAVO file with two names"
      lower := { names := [(0, 0), (1, 0)], inodes := [(0, { id := none, data := 7 })], nextIno := 1, marker := 0 }
      overlay := { spec := { names := [(0, 100), (1, 100)], data := [(100, 7)] }, nextOid := 200, nextVal := 1, base := [100] } },
    { name := "two pre-PAVO files"
      lower := { names := [(0, 0), (1, 1)], inodes := [(0, { id := none, data := 7 }), (1, { id := none, data := 8 })],
                 nextIno := 2, marker := 0 }
      overlay := { spec := { names := [(0, 100), (1, 101)], data := [(100, 7), (101, 8)] }, nextOid := 200, nextVal := 1,
                   base := [100, 101] } },
    -- An ignored file whose lower copy is stale (changed in RAM while
    -- ignored): adopting it must replace that copy (create-replaces).
    { name := "a pre-PAVO file and an ignored file changed in RAM"
      lower := { names := [(0, 0), (2, 1)], inodes := [(0, { id := none, data := 7 }), (1, { id := none, data := 9 })],
                 nextIno := 2, marker := 0 }
      overlay := { spec := { names := [(0, 100)], data := [(100, 7)] }, nextOid := 200, nextVal := 1, base := [100],
                   hidden := [(2, 5)] }
      junk := [2] } ]

/-- The records before the last fsync in `ops`. -/
def fsyncPoint (o : Overlay) (ops : List Op) : Nat := Id.run do
  let mut cur := o
  let mut count := 0
  let mut point := 0
  for op in ops do
    match cur.step op with
    | none => pure ()
    | some (rs, o') =>
      cur := o'
      count := count + rs.length
      if op == .fsync then point := count
  return point

def records (o : Overlay) (ops : List Op) : List Rec := Id.run do
  let mut cur := o
  let mut out := []
  for op in ops do
    match cur.step op with
    | none => pure ()
    | some (rs, o') =>
      cur := o'
      out := out ++ rs
  return out

/-- Valid sequences up to `len` operations. -/
partial def opSeqs (o : Overlay) (len : Nat) : List (List Op) :=
  if len == 0 then [[]]
  else [[]] ++ allOps.flatMap fun op =>
    match o.step op with
    | none => []
    | some (_, o') => (opSeqs o' (len - 1)).map (op :: ·)

def specAfter (s0 : Spec) (rs : List Rec) (k : Nat) : Spec := (rs.take k).foldl Spec.apply s0

structure Counterexample where
  start : String
  ops : List Op
  recs : List Rec
  ckpt : List Nat
  crashAfter : Nat
  durable : Nat
  crashed : Lower
  recovered : Lower
deriving Repr

/-- Checkpoint policies: none, after every record, after every other one. -/
def policies (n : Nat) : List (List Nat) :=
  [[], List.range n, (List.range n).filter (· % 2 == 1)]

def checkSeq (rules : Rules) (st : Start) (ops : List Op) : Option Counterexample := Id.run do
  let rs := records st.overlay ops
  let f := fsyncPoint st.overlay ops
  for ck in policies rs.length do
    let trace := writeback rules st.lower rs ck
    for p in [0:trace.length + 1] do
      -- Records writeback has started applying must be durable in the log.
      let started := if p == 0 then 0 else trace[p - 1]!.1 + 1
      for (crashed, ckptLsn) in crashStates st.lower trace p do
        for d in [max started f:rs.length + 1] do
          let rec_ := recover rules crashed rs ckptLsn d
          let ok := (List.range (d + 1)).any fun k => k >= f && agrees rec_ (specAfter st.overlay.spec rs k) st.junk
          if !ok then
            return some { start := st.name, ops, recs := rs, ckpt := ck, crashAfter := p, durable := d, crashed, recovered := rec_ }
  return none

/-- Checks every start and sequence up to `len` ops; the first counterexample,
and how many sequences were checked. -/
def checkAll (rules : Rules) (len : Nat) : Option Counterexample × Nat := Id.run do
  let mut n := 0
  for st in starts do
    for ops in opSeqs st.overlay len do
      n := n + 1
      if let some c := checkSeq rules st ops then
        return (some c, n)
  return (none, n)

end Pavo
