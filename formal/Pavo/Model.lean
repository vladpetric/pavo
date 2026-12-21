/-!
# A model of PAVO's writeback, crash and recovery

DESIGN.md §8 and §9; the code is `crates/pavo-core/src/apply.rs`,
`writeback.rs` and `recovery.rs`.

The lower filesystem is a flat namespace (names map to inodes) whose inodes
carry an optional PAVO identity (`trusted.pavo.id`) and a data value. The
overlay turns operations into log records. Writeback applies records in
order, producing *effects* on the lower filesystem. A crash keeps:

* a prefix of the log, no shorter than the last fsync and no shorter than
  what writeback had applied (writeback only applies durable records);
* of the lower filesystem, a prefix of its metadata effects that includes
  everything before the last `syncfs` (metadata is journaled in order), and
  for each inode any data value written no earlier than its last sync;
* the checkpoint written after the last completed `syncfs`.

Recovery replays the durable log from the checkpoint, skipping namespace
records below the applied marker. The property checked (`Check.lean`):
recovery always ends in a state the overlay passed through, no older than the
last fsync.

Rules 1, 2 and 4 of DESIGN.md §8 are toggles (`Rules`); rule 4 was found by
this checker. Directories, ignored files and xattrs are not modelled; the
namespace is flat, so rule 3 (directory moves are checkpoints) does not
arise.
-/

namespace Pavo

abbrev Name := Nat
abbrev Oid := Nat
abbrev Ino := Nat

/-- A record's view of an object: its id, and whether it may still be an
unstamped object that predates PAVO. -/
structure Obj where
  oid : Oid
  base : Bool
deriving DecidableEq, Repr, Inhabited

inductive Rec where
  | create (n : Name) (o : Obj)
  | write (n : Name) (o : Obj) (v : Nat)
  | remove (n : Name) (o : Obj)
  | rename (a b : Name) (o : Obj) (rep : Option Obj)
  | link (a b : Name) (o : Obj)
deriving DecidableEq, Repr, Inhabited

def Rec.isNamespace : Rec → Bool
  | .write .. => false
  | _ => true

/-! ## The overlay: what the user sees -/

structure Spec where
  names : List (Name × Oid)
  data : List (Oid × Nat)
deriving DecidableEq, Repr, Inhabited

def lookup {α β} [BEq α] (l : List (α × β)) (k : α) : Option β :=
  (l.find? (·.1 == k)).map (·.2)

def assign {α β} [BEq α] (l : List (α × β)) (k : α) (v : Option β) : List (α × β) :=
  let rest := l.filter (·.1 != k)
  match v with
  | some x => (k, x) :: rest
  | none => rest

/-- What a record means, applied to the overlay state. -/
def Spec.apply (s : Spec) : Rec → Spec
  | .create n o => { names := assign s.names n (some o.oid), data := assign s.data o.oid (some 0) }
  | .write _ o v => { s with data := assign s.data o.oid (some v) }
  | .remove n _ => { s with names := assign s.names n none }
  | .rename a b _ _ => { s with names := assign (assign s.names b (lookup s.names a)) a none }
  | .link a b _ => { s with names := assign s.names b (lookup s.names a) }

/-! ## The lower filesystem -/

structure Inode where
  id : Option Oid
  data : Nat
  /-- `trusted.pavo.lsn`: this object's records below it are applied and
  durable (stamped before the object loses or moves a name). -/
  lsn : Nat := 0
deriving DecidableEq, Repr, Inhabited

structure Lower where
  names : List (Name × Ino)
  inodes : List (Ino × Inode)
  nextIno : Ino
  /-- `trusted.pavo.applied`: namespace records below it are applied. -/
  marker : Nat
deriving DecidableEq, Repr, Inhabited

/-- Changes writeback makes to the lower filesystem. Metadata effects become
durable in order; data effects per inode, by sync. -/
inductive Effect where
  | setName (n : Name) (i : Option Ino)
  /-- `renameat2`: one atomic metadata change. -/
  | move (a b : Name)
  | newInode (i : Ino) (id : Oid)
  | stamp (i : Ino) (id : Oid)
  | markLsn (i : Ino) (lsn : Nat)
  | setMarker (m : Nat)
  | setData (i : Ino) (v : Nat)
  | fsync (i : Ino)
  | syncfs
  /-- The log superblock's checkpoint moves to this LSN (after a syncfs). -/
  | checkpoint (lsn : Nat)
deriving DecidableEq, Repr, Inhabited

def Effect.isMeta : Effect → Bool
  | .setName .. | .move .. | .newInode .. | .stamp .. | .markLsn .. | .setMarker .. => true
  | _ => false

def Lower.inode (l : Lower) (i : Ino) : Inode := (lookup l.inodes i).getD default

def Lower.effect (l : Lower) : Effect → Lower
  | .setName n i => { l with names := assign l.names n i }
  | .move a b => { l with names := assign (assign l.names b (lookup l.names a)) a none }
  | .newInode i id => { l with inodes := assign l.inodes i (some { id := some id, data := 0 }),
                               nextIno := max l.nextIno (i + 1) }
  | .stamp i id => { l with inodes := assign l.inodes i (some { l.inode i with id := some id }) }
  | .setMarker m => { l with marker := m }
  | .markLsn i lsn => { l with inodes := assign l.inodes i (some { l.inode i with lsn := lsn }) }
  | .setData i v => { l with inodes := assign l.inodes i (some { l.inode i with data := v }) }
  | _ => l

/-- `Lower::matches`: is the object at `n` the record's object? -/
def Lower.matches (l : Lower) (n : Name) (o : Obj) : Bool :=
  match lookup l.names n with
  | none => false
  | some i =>
    match (l.inode i).id with
    | some id => id == o.oid
    | none => o.base

/-! ## Applying one record (apply.rs) -/

/-- Toggles for the safety rules, so the checker can show each is needed. -/
structure Rules where
  /-- Rule 1: the applied marker. -/
  marker : Bool := true
  /-- Rule 2: fdatasync a file with unsynced data before it moves. -/
  syncBeforeMove : Bool := true
  /-- Stamp a pre-PAVO object before it moves. -/
  stamp : Bool := true
  /-- A create replaces a stale object at its name. -/
  replace : Bool := true
  /-- Rule 4: an object losing or moving a name gets `trusted.pavo.lsn`, and
  recovery skips its older records. -/
  objLsn : Bool := true
deriving Repr, Inhabited

/-- The effects of applying `r` (at LSN `lsn`) to `l`, the current
(page-cache) state of the lower filesystem. `dirty` holds inodes with data
not yet synced. -/
def applyRec (rules : Rules) (l : Lower) (dirty : List Ino) (lsn : Nat) (r : Rec) : List Effect :=
  let stampE (n : Name) (o : Obj) : List Effect :=
    match lookup l.names n with
    | some i => if rules.stamp && o.base && (l.inode i).id.isNone then [.stamp i o.oid] else []
    | none => []
  let syncE (n : Name) : List Effect :=
    match lookup l.names n with
    | some i => if rules.syncBeforeMove && dirty.contains i then [.fsync i] else []
    | none => []
  -- Rule 4: the object's records so far are durable and below its lsn mark.
  let markE (n : Name) : List Effect :=
    match lookup l.names n with
    | some i => if rules.objLsn then [.markLsn i lsn] else []
    | none => []
  -- `sync_file(.., only_if_linked)`: an object losing one name but keeping
  -- another must have its data durable first.
  let syncLinkedE (n : Name) : List Effect :=
    match lookup l.names n with
    | some i => if (l.names.filter (·.2 == i)).length > 1 then syncE n ++ markE n else []
    | none => []
  let body : List Effect :=
    match r with
    | .create n o =>
      if l.matches n o then []
      else if (lookup l.names n).isSome && !rules.replace then []
      else [.newInode l.nextIno o.oid, .setName n (some l.nextIno)]
    | .write n o v =>
      match lookup l.names n with
      | some i => if l.matches n o then [.setData i v] else []
      | none => []
    | .remove n o => if l.matches n o then syncLinkedE n ++ [.setName n none] else []
    | .rename a b o rep =>
      if !l.matches a o then []
      else
        let target := lookup l.names b
        let ok := match rep, target with
          | none, some _ => false
          | some ro, some _ => l.matches b ro
          | _, none => true
        let victim := match rep with
          | some _ => syncLinkedE b
          | none => []
        if ok then stampE a o ++ syncE a ++ markE a ++ victim ++ [.move a b] else []
    | .link a b o =>
      if !l.matches a o || (lookup l.names b).isSome then []
      else stampE a o ++ [.setName b (lookup l.names a)]
  if r.isNamespace && rules.marker then body ++ [.setMarker (lsn + 1)] else body

def applyAll (l : Lower) (es : List Effect) : Lower := es.foldl Lower.effect l

/-! ## Writeback and its trace -/

/-- Writeback over records `rs` (LSNs from 0), checkpointing (syncfs, then the
log superblock) after each record whose index is in `ckpt`. Returns the
effect trace, with the index of the record each effect belongs to. -/
def writeback (rules : Rules) (l0 : Lower) (rs : List Rec) (ckpt : List Nat) : List (Nat × Effect) := Id.run do
  let mut l := l0
  let mut dirty : List Ino := []
  let mut trace : List (Nat × Effect) := []
  for h : idx in [0:rs.length] do
    let r := rs[idx]
    let es := applyRec rules l dirty idx r
    for e in es do
      l := l.effect e
      match e with
      | .setData i _ => dirty := i :: dirty
      | _ => pure ()
      trace := trace ++ [(idx, e)]
    if ckpt.contains idx then
      trace := trace ++ [(idx, .syncfs), (idx, .checkpoint (idx + 1))]
      dirty := []
  return trace

/-! ## Crash states -/

/-- Every lower state a crash after the first `p` effects of `trace` can
leave, with the checkpoint it leaves in the log superblock. -/
def crashStates (l0 : Lower) (trace : List (Nat × Effect)) (p : Nat) : List (Lower × Nat) := Id.run do
  let done := trace.take p |>.map (·.2)
  -- Everything before the last syncfs is durable.
  let lastSync := (done.zipIdx.filter (fun (e, _) => e == .syncfs)).foldl (fun _ (_, i) => i + 1) 0
  let ckpt := done.foldl (fun c e => match e with | .checkpoint x => x | _ => c) 0
  let metaIdx := (done.zipIdx.filter (fun (e, _) => e.isMeta)).map (·.2)
  let mut out : List (Lower × Nat) := []
  -- m: how many of the executed effects' metadata survive (at least all
  -- before the last syncfs).
  for m in [lastSync:p+1] do
    let metaKept := done.zipIdx.filter (fun (e, i) => e.isMeta && i < m) |>.map (·.1)
    let base := applyAll l0 metaKept
    let _ := metaIdx
    -- Data: per inode, any value written at or after its last sync.
    let inos := (base.inodes.map (·.1))
    let mut choices : List Lower := [base]
    for ino in inos do
      let syncAt := (done.zipIdx.filter (fun (e, _) => e == .syncfs || e == .fsync ino)).foldl (fun _ (_, i) => i + 1) 0
      let synced := (done.take syncAt).foldl (fun v e => match e with | .setData i x => if i == ino then some x else v | _ => v) none
      let later := (done.drop syncAt).filterMap (fun e => match e with | .setData i x => if i == ino then some x else none | _ => none)
      let initial := (lookup l0.inodes ino).map (·.data)
      let opts : List (Option Nat) := (synced.orElse (fun _ => initial)) :: later.map some
      choices := choices.flatMap (fun c => opts.map (fun o => match o with
        | some v => c.effect (.setData ino v)
        | none => { c with inodes := assign c.inodes ino (some { c.inode ino with data := 0 }) }))
    out := out ++ choices.map (·, ckpt)
  return out.eraseDups

/-! ## Recovery (recovery.rs) -/

def recover (rules : Rules) (l : Lower) (rs : List Rec) (ckpt durable : Nat) : Lower := Id.run do
  let mut cur := l
  let marker := l.marker
  for h : idx in [0:rs.length] do
    if idx < ckpt || idx >= durable then continue
    let r := rs[idx]
    if rules.marker && r.isNamespace && idx < marker then continue
    if rules.objLsn then
      if let .write n _ _ := r then
        if let some i := lookup cur.names n then
          if idx < (cur.inode i).lsn then continue
    let es := applyRec rules cur [] idx r
    cur := applyAll cur es
  return cur

/-! ## Comparing a lower state with an overlay state -/

def NAMES : List Name := [0, 1, 2]

/-- The lower state shows the overlay state: the same names, the same data
under them, and two names share an inode exactly when they share an object.
Names in `junk` may hold a stale object while the overlay has none there (an
ignored name's leftover, which the crash property does not cover). -/
def agrees (l : Lower) (s : Spec) (junk : List Name := []) : Bool :=
  NAMES.all (fun n =>
    let li := lookup l.names n
    let so := lookup s.names n
    match li, so with
    | none, none => true
    | some _, none => junk.contains n
    | some i, some o => (l.inode i).data == (lookup s.data o).getD 0
    | _, _ => false) &&
  NAMES.all (fun a => NAMES.all (fun b =>
    match lookup l.names a, lookup l.names b, lookup s.names a, lookup s.names b with
    | some x, some y, some p, some q => (x == y) == (p == q)
    | _, _, _, _ => true))

end Pavo
