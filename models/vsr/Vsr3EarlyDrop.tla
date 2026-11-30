---- MODULE Vsr3EarlyDrop ----
\* A TLC run of Vsr with the install as crates/vsr takes it (README.md, "Install
\* with prepares held"): before its log_view moves, a new primary drops its ops
\* that disagree with the selected log and takes that log's next prepare. A view
\* change that interrupts it then reports that log under the old log_view. The
\* bounds are in Vsr3EarlyDrop.cfg.
EXTENDS Vsr

\* How many leading slots of l name the views of hs.
Agree(l, hs) == Max({k \in 0 .. Len(l) : k <= Len(hs) /\ \A i \in 1 .. k : l[i].v = hs[i]})

\* Every do_view_change of Q with the highest (log_view, op). Early drops make
\* logs of equal (log_view, op) differ, and the replica keeps the first of them
\* it hears; Best would try only one.
Tied(Q) == {d \in Q : \A d2 \in Q : \/ d2.lv < d.lv
                                    \/ d2.lv = d.lv /\ Len(d2.log) <= Len(d.log)}

\* A quorum of do_view_change messages of p's view, its own among them.
Quorums(p) == {Q \in SUBSET {d \in dvc : d.v = view[p]} :
                  /\ \E d \in Q : d.from = p
                  /\ Cardinality({d.from : d \in Q}) >= Qv}

TakeSelected(p) ==
    /\ p = Primary(view[p]) /\ status[p] = "view_change" /\ logView[p] < view[p]
    /\ \E Q \in Quorums(p) : \E d \in Tied(Q) :
          LET b == d.log
              k == Agree(log[p], b)
          IN /\ k < Len(b)
             /\ log' = [log EXCEPT ![p] =
                          Append(SubSeq(@, 1, k), [v |-> b[k + 1], s |-> "pending"])]
    /\ UNCHANGED <<status, view, logView, vhead, dvc, prep, crashes, corruptions>>

\* InstallLog of Vsr, from any tied log.
InstallTied(p) ==
    /\ p = Primary(view[p]) /\ status[p] = "view_change" /\ logView[p] < view[p]
    /\ \E Q \in Quorums(p) : \E d \in Tied(Q) :
          log' = [log EXCEPT ![p] = Merge(log[p], d.log)]
    /\ logView' = [logView EXCEPT ![p] = view[p]]
    /\ vhead' = [vhead EXCEPT ![p] = SuperblockHeaders(Headers(log'[p]))]
    /\ UNCHANGED <<status, view, dvc, prep, crashes, corruptions>>

\* Step of Vsr, with TakeSelected and InstallTied.
StepEarlyDrop ==
    \E r \in R :
        \/ ClientRequest(r)
        \/ \E m \in prep : ReceivePrepare(r, m)
        \/ \E i \in Slots(r) :
              \/ WriteDurable(r, i)
              \/ Corrupt(r, i)
              \/ Truncate(r, i)
        \/ \E v \in 1 .. MaxView : JoinView(r, v)
        \/ InstallTied(r)
        \/ StartView(r)
        \/ \E m \in sv : ReceiveStartView(r, m)
        \/ \E s \in R : \E i \in Slots(r) : Repair(r, s, i)
        \/ \E torn \in BOOLEAN : Crash(r, torn)
        \/ TakeSelected(r)

\* TypeOK without its superblock clause: the early drop leaves the superblock
\* naming the old log_view's log until the install rewrites it.
TypeOKEarlyDrop ==
    /\ status \in [R -> Status]
    /\ view \in [R -> 0 .. MaxView]
    /\ logView \in [R -> 0 .. MaxView]
    /\ \A r \in R :
          /\ logView[r] <= view[r]
          /\ Len(log[r]) <= MaxOps
          /\ \A i \in Slots(r) : log[r][i] \in Slot
====
