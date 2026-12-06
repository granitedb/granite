//! Clients of a `granite_vsr` group, their calls recorded as a
//! [`History`] and checked for linearizability against the reference model
//! (T2.3.2).
//!
//! A group of replicas runs as in crate::replica, each on its own simulated
//! node, but executes model operations: each replica's state machine holds
//! its own [`Model`] and applies, in op order, the operation each committed
//! request names. A client node opens one connection per client, to
//! replica 0 at first. Each client has one call in flight: it draws an
//! operation from a [`Workload`], records the invocation, sends a request
//! once, and records the reply's outcome, with the reply's op number as the
//! hint. A call with no reply within [`TIMEOUT`] is given up and stays
//! open. The client then closes its connection and goes on with a new call
//! to the next replica, so that it finds the primary after a view change.
//! A backup answers a request with the view hint, a pong naming its view,
//! and a replica pushes the hint to its clients when it starts a view: a
//! client that learns of another primary gives its call up the same way and
//! turns to that primary.
//!
//! Scaffolding, so that no codec of operations and outcomes is needed: a
//! request's body is the call's id, which the state machines look up in a
//! [`Store`] that the driver shares with them, and a reply's body is the
//! index of the outcome the replying replica's model computed, also kept
//! there. The store also notes the op each call was first executed at, the
//! hint of a call left open.
//!
//! Faults: message drop, delay and reordering, crashes, and network faults
//! with crashes, for [`FAULT_TIME`] as in crate::replica, after which the
//! run goes on with none until [`FAULT_DURATION`]; its calls are spread
//! over the whole run, so that calls after a view change read what calls
//! before it wrote. A crashed replica stays down. Duplicated messages are
//! left out: with no client
//! sessions yet (T2.2.9) the group executes a duplicated request twice, and
//! the checker would rightly fail it (invariant 4). [`RETRY`] is the
//! injected bug that shows it: its clients send a request again when its
//! reply is late.

use std::cell::RefCell;
use std::rc::Rc;

use granite_base::constants::FORMAT;
use granite_base::header::{Command, Header, Operation, VERSION};
use granite_io::conformance::seal;
use granite_io::event_loop::EventLoop;
use granite_io::memory::SplitMix64;
use granite_io::message_pool::MessagePool;
use granite_io::{Completion, Connection, Network, Peer};
use granite_schema::{Catalog, Column, Kind, Layout, Partitioning, Retention, Table, TableGroup};
use granite_types::Type;
use granite_types::key::Order;
use granite_vsr::{Config, Replica, StateMachine};
use zerocopy::IntoBytes;

use crate::history::{CallId, History};
use crate::linearizability;
use crate::model::workload::Workload;
use crate::model::{Engine, Model, Op, Outcome};
use crate::network::{self, Fabric, Latency, Nic};
use crate::node;
use crate::replica::{
    self, BUDGETS, COMPLETIONS, DISK_CAPACITY, DURATION, FAULT_DURATION, FAULT_TIME, Faults,
    MILLISECOND, NIC_CAPACITY, TICK, zones,
};
use crate::runner::{Event as LogEvent, Failure, Log, Scenario};
use crate::storage::{self, Disk, Group};
use crate::{Node, Scheduler};

const HEADER: usize = size_of::<Header>();
/// Clients, each with one connection and one call in flight.
pub const CLIENTS: u32 = 4;
/// Calls the clients invoke in a run with no fault.
pub const CALLS: u64 = 200;
/// Calls in a run with faults, an idle client invoking one on a tick in
/// `FAULT_INVOKE_EVERY`, which spreads them over about 4 s.
pub const FAULT_CALLS: u64 = 400;
const FAULT_INVOKE_EVERY: u64 = 40;
/// How long a client waits for a reply before it gives the call up.
pub const TIMEOUT: u64 = 20 * MILLISECOND;
/// The group's buffers, and each client's receive and send.
pub const POOL: u32 = replica::POOL + 2 * CLIENTS;

/// The catalog clients write and read: one immutable table, partitioned by
/// `k`, keyed by `(k, a, b)`, with one value column. The workload draws four
/// values per column, so the table holds at most 64 rows and calls collide.
pub fn catalog() -> Catalog {
    let column = |name: &str| Column {
        name: name.into(),
        ty: Type::U8,
    };
    Catalog {
        version: 1,
        groups: vec![TableGroup {
            name: "items".into(),
            partitioning: Partitioning::Hash,
            partition_key: vec![column("k")],
            tables: vec![Table {
                name: "item".into(),
                kind: Kind::Immutable,
                columns: ["k", "a", "b", "v"].map(column).to_vec(),
                primary_key: vec![(0, Order::Asc), (1, Order::Asc), (2, Order::Asc)],
                layout: Some(Layout::Row),
                retention: Retention::Forever,
                time_bucket: None,
            }],
        }],
    }
}

/// What the driver shares with the state machines.
#[derive(Default)]
pub struct Store {
    /// The operation of each call, by call id.
    ops: Vec<Op>,
    /// The op each call was first executed at, by call id.
    executed: Vec<Option<u64>>,
    /// Every outcome a replica computed, by the index its reply names.
    outcomes: Vec<Outcome>,
}

/// A replica's state machine: its own model, applying the operation each
/// committed request names.
struct Machine {
    model: Model,
    store: Rc<RefCell<Store>>,
}

impl StateMachine for Machine {
    fn execute(
        &mut self,
        op: u64,
        timestamp: u64,
        _: Operation,
        body: &[u8],
        reply: &mut [u8],
    ) -> u32 {
        let id = u64::from_le_bytes(body[..8].try_into().expect("a call id")) as usize;
        let store = &mut *self.store.borrow_mut();
        let outcome = self.model.apply(timestamp, &store.ops[id]);
        store.executed[id].get_or_insert(op);
        reply[..8].copy_from_slice(&(store.outcomes.len() as u64).to_le_bytes());
        store.outcomes.push(outcome);
        8
    }

    fn events(&self, _: Operation, _: &[u8]) -> u64 {
        1
    }
}

/// Tag kinds, in the high 16 bits of a tag; the client is below.
const T_CONNECT: u64 = 1;
const T_SEND: u64 = 2;
const T_RECV: u64 = 3;

#[derive(Default)]
struct Client {
    connection: Option<Connection>,
    connecting: bool,
    posted: bool,
    /// The call in flight, its request number, and when it is given up.
    call: Option<(CallId, u32, u64)>,
    request: u32,
    /// The replica it sends to.
    target: u64,
}

/// The clients and their node's network endpoint.
struct Clients {
    nic: Nic,
    clients: Vec<Client>,
    history: History,
    workload: Workload,
    random: SplitMix64,
    cluster: u128,
    group: u32,
    replicas: u64,
    /// Calls to invoke, and the chance an idle client invokes one on a tick.
    calls: u64,
    invoke_every: u64,
    /// The injected bug: send a late call's request again.
    retry: bool,
}

impl Clients {
    /// Takes every completion due on the client node.
    fn poll(&mut self, now: u64, store: &Store) {
        while let Some(completion) = self.nic.poll() {
            let i = (completion.tag() & 0xffff) as usize;
            match completion {
                Completion::Connected { result, .. } => {
                    self.clients[i].connecting = false;
                    self.clients[i].connection = result.ok();
                    if result.is_err() {
                        self.give_up(i);
                    }
                }
                Completion::Received { buffer, result, .. } => {
                    let client = &mut self.clients[i];
                    client.posted = false;
                    if client.connection.is_none() {
                        continue; // Closed by `give_up`.
                    }
                    let Ok(len) = result else {
                        self.give_up(i);
                        continue;
                    };
                    let bytes = &buffer.bytes()[..len as usize];
                    let header = Header::decode(bytes).expect("replicas send valid messages");
                    // The view hint; a client reads only its view.
                    if header.command() == Some(Command::Pong) {
                        let primary = u64::from(header.view.get()) % self.replicas;
                        if primary == client.target {
                            self.post(i, buffer);
                        } else {
                            self.give_up(i);
                            self.clients[i].target = primary;
                        }
                        continue;
                    }
                    assert_eq!(header.command(), Some(Command::Reply));
                    // A reply to a call given up earlier is not this call's.
                    if let Some((id, request, _)) = client.call
                        && header.request.get() == request
                    {
                        let body = &bytes[HEADER..];
                        let index = u64::from_le_bytes(body[..8].try_into().expect("an index"));
                        let outcome = store.outcomes[index as usize].clone();
                        self.history.complete(id, now, outcome, header.op.get());
                        client.call = None;
                    }
                    self.post(i, buffer);
                }
                Completion::Sent { .. } => {}
                _ => unreachable!("the client node has no disk"),
            }
        }
    }

    /// Client `i` gives up its call, which stays open, closes its
    /// connection, and turns to the next replica.
    fn give_up(&mut self, i: usize) {
        let client = &mut self.clients[i];
        client.call = None;
        if let Some(connection) = client.connection.take() {
            self.nic.close(connection);
        }
        client.target = (client.target + 1) % self.replicas;
    }

    fn post(&mut self, i: usize, buffer: granite_io::message_pool::Message) {
        let client = &mut self.clients[i];
        let Some(connection) = client.connection else {
            return;
        };
        let tag = T_RECV << 48 | i as u64;
        client.posted = self.nic.recv(tag, connection, buffer).is_ok();
    }

    /// Once per tick: connects, posts receives, gives up or retries late
    /// calls, and invokes new ones.
    fn tick(&mut self, now: u64, store: &mut Store, pool: &MessagePool, log: &mut Log) {
        for i in 0..self.clients.len() {
            let client = &mut self.clients[i];
            // A receive posted on a closed connection completes first.
            if client.connection.is_none() && !client.connecting && !client.posted {
                let tag = T_CONNECT << 48 | i as u64;
                client.connecting = self.nic.connect(tag, Peer(client.target)).is_ok();
            }
            if client.connection.is_some()
                && !client.posted
                && let Some(buffer) = pool.acquire()
            {
                self.post(i, buffer);
            }
            let client = &mut self.clients[i];
            let Some(connection) = client.connection else {
                continue;
            };
            match client.call {
                Some((id, request, late)) if now >= late => {
                    if self.retry {
                        client.call = Some((id, request, now + TIMEOUT));
                        log.push(now, LogEvent::Note("retry", u64::from(id)));
                        self.send(i, connection, id, request, pool);
                    } else {
                        self.give_up(i);
                    }
                }
                Some(_) => {}
                None if (self.history.calls().len() as u64) < self.calls
                    && self.random.next_u64().is_multiple_of(self.invoke_every) =>
                {
                    let op = self.workload.next_op();
                    let id = self.history.invoke(i as u32, now, op.clone());
                    store.ops.push(op);
                    store.executed.push(None);
                    client.request += 1;
                    let request = client.request;
                    client.call = Some((id, request, now + TIMEOUT));
                    self.send(i, connection, id, request, pool);
                }
                None => {}
            }
        }
    }

    /// Sends client `i`'s request number `request` for call `id`. One lost
    /// for want of a buffer or room is a lost message.
    fn send(
        &mut self,
        i: usize,
        connection: Connection,
        id: CallId,
        request: u32,
        pool: &MessagePool,
    ) {
        let Some(mut message) = pool.acquire() else {
            return;
        };
        let body = u64::from(id).to_le_bytes();
        // A valid header to start from, whose fields are then set.
        let mut bytes = [0; FORMAT.header_size as usize];
        seal(&mut bytes, FORMAT.header_size as u32, 0);
        let mut header = *Header::decode(&bytes).expect("sealed");
        header.op = 0.into();
        header.cluster = self.cluster.into();
        header.group = self.group.into();
        header.client = u128::from(i as u64 + 1).into();
        header.request = request.into();
        header.command = Command::Request as u8;
        header.operation = Operation::Insert as u8;
        header.version = VERSION;
        header.seal(&body);
        let buffer = message.bytes_mut().expect("only handle");
        buffer[..HEADER].copy_from_slice(header.as_bytes());
        buffer[HEADER..HEADER + body.len()].copy_from_slice(&body);
        let tag = T_SEND << 48 | i as u64;
        let _ = self.nic.send(tag, connection, header.size.get(), message);
    }
}

#[derive(Debug, Hash)]
enum Event {
    Tick,
    Wake,
}

/// Runs a group of `replicas` replicas and [`CLIENTS`] clients from `seed`
/// for `DURATION` of virtual time, or with faults for [`FAULT_DURATION`],
/// injecting `faults` until [`FAULT_TIME`]; with `retry`, the clients send
/// late requests again. The clients send to replica `first` at first.
/// Returns the clients' history.
pub fn run(
    seed: u64,
    replicas: u8,
    faults: Faults,
    retry: bool,
    first: u64,
    pool: &MessagePool,
    log: &mut Log,
) -> History {
    let (cluster, group) = replica::ids(seed);
    let n = usize::from(replicas);
    let active = faults.active();
    let (duration, calls, invoke_every) = match active {
        true => (FAULT_DURATION, FAULT_CALLS, FAULT_INVOKE_EVERY),
        false => (DURATION, CALLS, 2),
    };
    let partitions = faults.network.symmetric_partition | faults.network.asymmetric_partition != 0;
    // Room for the wake-ups an earlier one superseded, still queued.
    let mut sim = Scheduler::new(seed, 1_000);
    let storage = Group::new(n, n / 2 + 1, zones());
    let fabric = Fabric::new(faults.network, Latency::DATA_CENTER, 64, &mut sim);
    let process = node::Faults {
        crash: faults.crash,
        ..node::Faults::default()
    };
    let mut nodes: Vec<Node> = (0..n)
        .map(|i| {
            let disk = Disk::new(
                &storage,
                i,
                DISK_CAPACITY,
                storage::Faults::default(),
                &mut sim,
            );
            let nic = Nic::new(&fabric, Peer(i as u64), NIC_CAPACITY, &mut sim);
            Node::with_faults(disk, nic, process, &mut sim)
        })
        .collect();
    let catalog = catalog();
    let mut clients = Clients {
        nic: Nic::new(&fabric, Peer(n as u64), NIC_CAPACITY, &mut sim),
        clients: (0..CLIENTS)
            .map(|_| Client {
                target: first,
                ..Client::default()
            })
            .collect(),
        history: History::default(),
        workload: Workload::new(&catalog, seed),
        random: SplitMix64(seed ^ 0x434c_4945_4e54),
        cluster,
        group,
        replicas: u64::from(replicas),
        calls,
        invoke_every,
        retry,
    };
    let store = Rc::new(RefCell::new(Store::default()));
    let mut loops: Vec<EventLoop> = (0..n)
        .map(|_| EventLoop::new(BUDGETS, COMPLETIONS, TICK, 0))
        .collect();
    let peers: Vec<Peer> = (0..replicas).map(|i| Peer(u64::from(i))).collect();
    let mut group_replicas: Vec<Option<Replica<'_, Machine>>> = (0..replicas)
        .map(|replica| {
            let config = Config {
                cluster,
                group,
                replica,
                peers: peers.clone(),
            };
            let machine = Machine {
                model: Model::new(&catalog),
                store: store.clone(),
            };
            Some(Replica::new(
                &mut nodes[usize::from(replica)],
                config,
                machine,
                pool,
            ))
        })
        .collect();
    let mut network_faults = Vec::new();
    let mut wake = None;
    let ready = |nodes: &[Node], clients: &Clients| {
        (nodes.iter().filter_map(Node::ready_at))
            .chain(clients.nic.ready_at())
            .min()
    };
    let mut quiet = !active;
    sim.schedule(TICK, Event::Tick).expect("room");
    while sim.now() < duration {
        let now = sim.now();
        let mut first = true;
        while first || ready(&nodes, &clients).is_some_and(|at| at <= now) {
            first = false;
            for i in 0..n {
                if let Some(replica) = group_replicas[i].as_mut() {
                    loops[i].iterate(&mut nodes[i], replica);
                }
            }
            clients.poll(now, &store.borrow());
            for i in 0..n {
                if nodes[i].down() && group_replicas[i].take().is_some() {
                    log.push(now, LogEvent::Note("crash", i as u64));
                }
            }
        }
        fabric.faults(&mut network_faults);
        for fault in network_faults.drain(..) {
            log.push(now, LogEvent::Network(fault));
        }
        if let Some(at) = ready(&nodes, &clients)
            && wake.is_none_or(|w| at < w)
        {
            sim.schedule(at, Event::Wake).expect("room");
            wake = Some(at);
        }
        match sim.step().expect("the tick is always scheduled") {
            Event::Tick => {
                sim.schedule(sim.now() + TICK, Event::Tick).expect("room");
                if !quiet && sim.now() >= FAULT_TIME {
                    quiet = true;
                    fabric.set_faults(network::Faults::default());
                    for node in &mut nodes {
                        node.set_faults(node::Faults::default());
                    }
                    log.push(sim.now(), LogEvent::Note("quiet", 0));
                }
                if partitions && !quiet {
                    fabric.tick();
                }
                clients.tick(sim.now(), &mut store.borrow_mut(), pool, log);
            }
            Event::Wake => {
                if wake == Some(sim.now()) {
                    wake = None;
                }
            }
        }
    }
    drop(group_replicas);
    let mut history = clients.history;
    let store = store.borrow();
    for (id, call) in (0..).zip(history.calls().to_vec()) {
        if call.reply.is_none()
            && let Some(op) = store.executed[id as usize]
        {
            history.hint(id, op);
        }
    }
    history
}

/// Message drop, delay and reordering, with no duplicates (see the module
/// documentation).
pub const MESSAGES: Faults = Faults {
    network: network::Faults {
        duplicate: 0,
        ..replica::Faults::MESSAGES.network
    },
    ..replica::Faults::MESSAGES
};

/// Message faults, connection resets, partitions and crashes, with no
/// duplicates: view changes.
pub const NETWORK_CRASHES: Faults = Faults {
    network: network::Faults {
        duplicate: 0,
        ..replica::Faults::NETWORK_CRASHES.network
    },
    ..replica::Faults::NETWORK_CRASHES
};

/// The runs of a seed.
pub const RUNS: [(u8, Faults, &str); 6] = [
    (3, Faults::NONE, "no faults"),
    (3, MESSAGES, "message faults"),
    (5, MESSAGES, "message faults"),
    (3, Faults::CRASHES, "crashes"),
    (3, NETWORK_CRASHES, "network faults and crashes"),
    (5, NETWORK_CRASHES, "network faults and crashes"),
];

const CHECKER: &str = "linearizability";

/// The checker's verdict on the history of a run with `faults`.
pub fn violation(history: &History, faults: Faults) -> Option<String> {
    let calls = history.calls();
    if let Err(violation) = linearizability::check(&catalog(), calls) {
        return Some(violation.to_string());
    }
    // With no fault every call completes, so the history is not vacuous.
    let replied = calls.iter().filter(|c| c.reply.is_some()).count() as u64;
    (!faults.active() && replied != CALLS)
        .then(|| format!("{replied} of {CALLS} calls replied with no fault"))
}

fn seed_run(seed: u64, log: &mut Log, pool: &MessagePool, retry: bool) -> Result<(), Failure> {
    for (replicas, faults, name) in RUNS {
        log.push(0, LogEvent::Note("replicas", u64::from(replicas)));
        let history = run(seed, replicas, faults, retry, 0, pool, log);
        if let Some(message) = violation(&history, faults) {
            return Err(Failure {
                checker: CHECKER,
                message: format!("{replicas} replicas, {name}: {message}"),
            });
        }
    }
    Ok(())
}

fn swarm(seed: u64) -> String {
    let (cluster, group) = replica::ids(seed);
    format!(
        "cluster {cluster:#x}, group {group}; {CLIENTS} clients, {CALLS} calls or {FAULT_CALLS} \
         with faults; 3 replicas with no faults, 3 and 5 with message faults, 3 with crashes, 3 \
         and 5 with network faults and crashes"
    )
}

pub const SCENARIO: Scenario = Scenario {
    name: "clients",
    pool: POOL,
    swarm,
    run: |seed, log, pool| seed_run(seed, log, pool, false),
};

/// The injected bug: clients send a late request again. With no client
/// sessions the group executes it again, and a retried insert replies that
/// its own rows exist.
pub const RETRY: Scenario = Scenario {
    name: "clients-retry",
    pool: POOL,
    swarm,
    run: |seed, log, pool| seed_run(seed, log, pool, true),
};
