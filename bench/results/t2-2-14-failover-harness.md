# Failover harness: runbook (T2.2.14)

`granite bench failover` measures failover time on real machines for the three hardware gates of T2.2.14. It has not been run on hardware yet: `granite start` does not run a VSR group until T2.3.1. This file says how to run it once that lands. Each run writes its own report; commit it as `bench/results/t2-2-14-failover-<date>.md`, with the hardware, the commit and the kill method filled in (document 06 section 0).

## What it measures

A writer on a client machine in the same data center sends one-event inserts to one group, one at a time. It follows the primary by the view in each reply and in the view hint (document 02 section 2, pong). A request with no answer within 50 ms, the client retry timeout of document 02 section 0, goes to the next replica.

Each trial:

1. Waits until writes have been acknowledged for `--settle-ms` in a row (default 1,000 ms; it gives up after 10 s).
2. Runs the `--kill` command on the primary of the last acknowledged write's view.
3. Measures the time from the start of the kill command to the first write acknowledged in a later view. This time includes the kill command itself, so it is an upper bound. The report lists each kill command's duration, so keep that command fast (see the SSH note below).
4. Runs the `--restart` command.

A trial with no write in a later view within 10 s fails, and counts as over 500 ms.

The report gives every trial's raw time, then p50, p99, p99.9, the maximum, how many trials were under 200 ms and how many were over 500 ms or failed. It ends with the verdict of the gate: under 200 ms in at least 99.9% of trials, and never over 500 ms. It also counts the view changes the writer saw. The exit status is 0 only when the verdict passes.

In the commands, `{replica}` is replaced by the primary's index and `{address}` by its address from `--replicas`. Both commands run with `sh -c`. The harness has no SSH or IPMI code of its own.

## Prerequisites

- T2.3.1 merged: `granite start` runs a VSR group.
- Three servers as in document 06 section 0, each running replica `i` of one group, named `node0` to `node2` below, and one client machine in the same data center.
- SSH from the client machine to each node, with a master connection held open so that each kill takes milliseconds, not a new handshake. For example, in `~/.ssh/config`:

  ```
  Host node*
      ControlMaster auto
      ControlPath ~/.ssh/cm-%r@%h:%p
      ControlPersist 1h
  ```

- The restart command must return only once the replica runs again and has caught up. Otherwise the next trial may kill a primary while only one other replica is up, and that trial fails for want of a quorum.

## Gate 1: 1,000 primary kills with SIGKILL and with power-off

```bash
granite bench failover --replicas node0:3001,node1:3001,node2:3001 --cluster <cluster> --group <group> --trials 1000 --kill 'ssh node{replica} pkill -KILL -x granite' --restart 'ssh node{replica} systemctl start granite && ssh node{replica} granite-wait-caught-up' --out sigkill.md
```

```bash
granite bench failover --replicas node0:3001,node1:3001,node2:3001 --cluster <cluster> --group <group> --trials 1000 --kill 'ipmitool -I lanplus -H node{replica}-bmc -U <user> -E chassis power off' --restart 'ipmitool -I lanplus -H node{replica}-bmc -U <user> -E chassis power on && until ssh node{replica} granite-wait-caught-up; do sleep 1; done' --out power-off.md
```

`granite-wait-caught-up` stands for whatever check T2.3.1 and T2.3.5 provide that the replica runs and has caught up; there is none yet. `-E` makes ipmitool read the password from the `IPMI_PASSWORD` environment variable, so it never appears in the command line or the report.

## Gate 2: 64 groups on the killed node

This gate cannot be run until a node runs several groups (the multi-shard process, T4.1.1). The harness writes to one group. Once T4.1.1 lands, it needs one writer per group, run in the same trial. That is a change to the harness.

## Gate 3: no false view change in 24 hours

Run the benchmark load (`granite bench`, T1.5.5 and T2.3.6) against the cluster. Next to it, run the writer with no kills for 24 hours:

```bash
granite bench failover --replicas node0:3001,node1:3001,node2:3001 --cluster <cluster> --group <group> --trials 0 --seconds 86400 --out quiet-24h.md
```

The report counts the view changes the writer saw, from the views in replies and hints, and passes only if it saw none.

## Tests of the harness

`crates/granite/src/failover.rs` (unit tests: message encoding, percentiles, the verdict, the report) and `crates/granite/tests/bench_failover.rs`, which runs the binary against a fake group of three replicas on loopback. In that test, the kill and restart commands mark a replica dead and alive with a file, and the fake moves to the next view 60 ms after its primary dies.
