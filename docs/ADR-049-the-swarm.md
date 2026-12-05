# ADR-049 — The swarm: intake, runs, and takeover by a public decider

**2026-12-05 update.** ADR-040 was withdrawn. References below to tool
approval requests, delete escalations, reminder-command authorization, and
the session write sandbox describe the earlier implementation. Dashboard
operator authentication uses `[operator_auth]` and `nucleus operator-auth`.


Date: 2026-11-17
Status: accepted as a design (decided by the operator in a design session on
2026-11-17). Nothing in it is built. The build order is §6. The facts that
were still open when it was written are §7.

**Relates to:**
- [[ADR-047]] — amended. Kept: the node daemon, declared capabilities,
  placement, the job manifest and the generated units. Removed: the fixed
  control plane with its manual, operator-confirmed move (§2 replaces it).
- [[ADR-036]] — amended. An issue starts a run (§3.2). The stages, the
  hidden-content check and the rule that network steps are Nucleus code stay,
  inside the run.
- [[ADR-042]] — extended. Engineers and area agents are the domain agents of
  the swarm. Skills are loaded per profile (§4.3).
- [[ADR-038]] — amended. A learned skill or knowledge change is applied
  without the operator's accept (§4.4).
- [[ADR-033]] — tasks stay the unit of one session's work on one node.
- [[ADR-043]] — a merged change reaches the live Nucleus only through a
  generation install (§3.5).
- An earlier design, ADR-048 (election by majority, a change log on every
  table, separate OS users), was built on a local branch, installed once and
  rolled back. It is not adopted. §8 records why and what this design does
  differently.

## 1. Context

The operator's concept is a swarm. One node, the primary, takes in everything
that arrives and gives it to agents on several machines. The swarm has two
purposes:

- **Capacity.** Work runs in parallel on several machines: a large build is
  split, each part is built on a node with free capacity, and the parts are
  joined.
- **Reliability.** When the primary or its network fails, another node does
  the primary's work with no action from the operator.

Two rules of the operator bind every part of this design:

1. The service never stops for reconciliation. Nodes reconcile on their own
   when they come back.
2. Nucleus messages the operator only about what needs him, once per problem.

The machines today: a server at home that is always on and has two internet
links (the homelab), the operator's Mac, and a server with a public address
(the VPS). More machines will be added.

### 1.1 Names

One name per thing, in the code, the dashboard and the texts.

| Name | Meaning |
|---|---|
| node | one machine in the swarm |
| primary | the node that takes in, dispatches, sends and runs the scheduled jobs |
| worker | every other node; a worker can become primary |
| decider | the service on the public machine that says which node is primary |
| intake | the step that assigns what arrives to a profile and a kind of work |
| run | one goal given to the swarm, from the split to the joined result |
| item | one part of a run, with its own clone and branch |
| task | one session that does one step of an item on one node (ADR-033) |
| lead | the agent that splits a run into items and joins them |
| engineer | the agent profile of one repository (ADR-042) |
| area agent | the agent profile of one area of the operator's life (ADR-042) |
| runner | the program a task's session runs in |

## 2. Reliability: takeover

### 2.1 Roles and the ordered list

The operator keeps one ordered list of the nodes that can be primary. The
homelab is first. The primary is not configured: it is the node the decider
names (§2.2). A node that is not primary is a worker.

### 2.2 The decider

A small service on the public machine, reached over HTTPS on the public
internet. It holds the ordered list and each node's last full report in
memory. Its state file holds node names and public keys, terms, report
numbers, times, closed reason words and the numeric identities needed to
keep a problem's notice stable. A promotion records the former primary's
pending approval count once (or explicitly unknown), never approval content.
Full reports, clone details and tailnet expiry are not written to disk.

For optional phone push it also holds the browser subscription endpoint,
its encryption keys and the VAPID private signing key in a private push
store, plus delivery keys, states and times. It holds no dashboard URL or
node-supplied notification text: registration carries neither; the honest
program's push texts form a compiled closed list. The push vendor receives
a fixed VAPID subject, not the dashboard address. It holds no WhatsApp device
and no shared application databases.

- Every node sends a signed report every few seconds: the result of its
  self-check (internet, WhatsApp connected, the ticks run) and its state
  (§2.5).
- The decider answers with the name of the primary, a term number and a
  validity time.
- **The rule:** the primary is the highest node in the list whose last report
  is recent, says "working", and is allowed to be primary (§2.5).
- It names a new primary only after the validity time it gave the old primary
  has passed.
- A primary that is alive and reports "not working" loses the job like one
  that does not report.
- The first node of the list gets the job back after it has reported "working"
  for the stable period.

Values: a takeover after about 2 minutes without a "working" report; the
stable period is 30 minutes. Both are settings.

**Why the reports travel over the public internet.** Outward actions (WhatsApp
above all) use the public internet. The nodes reach each other over the
private network. A node whose private network fails and whose internet works
would be invisible to the other nodes and still able to send. When the
liveness report uses the same path as the outward actions, a node that the
decider cannot see cannot send either.

**Workers do not vote.** A worker's observation of another node over the
private network is the measurement this design stops using for the decision.
Each node reports only about itself.

**Limits.** The decider decides alone. While it is down, no takeover can
happen. The current primary continues only on its peers' promises (amended
by the operator's decision D-S1.3, package S2b): while every other node of
the list confirms over the private network that it cannot reach the decider
either, holds no answer that names it with an equal or higher term, and
promises to take no permit for a stated time. If any node can reach the
decider, or does not answer, the primary stops when its permit ends. This is
a lease renewed by every other node, used only during a decider outage. Whoever controls the public machine
can name two primaries or none, causing duplicates or an outage. It also
knows the push endpoint, which identifies the operator's browser at the push
vendor, and can send a notification with any text to the operator's phone
by replacing the honest program. It gains no access to the operator's data.
The compiled texts constrain the honest implementation, not a party that
controls the machine. A second decider on another public machine can be
added later; then two of three must agree.

### 2.3 The send gate and the role switch

- **Role switch.** Each node stores the decider's last answer. While it names
  this node and is valid, the node runs the control jobs: intake, dispatch,
  the reminders tick, the work tick, the bot's sending. Otherwise it stops
  them.
- **Send gate.** Every outward action checks, immediately before it acts, that
  the stored answer is still valid and names this node, or, during a decider
  outage, that every other node of the list has promised to take no permit
  (package S2b), and that this node itself holds no running promise. If not,
  the action waits. No outward action has a path around the gate.

A primary that loses its internet keeps doing local work and cannot send.
Before it sends again it must ask the decider, which gives it the job back or
tells it that another node is primary.

### 2.4 Data

- **Normal time.** The primary clones each shared database to every worker
  every few seconds with SQLite's remote-copy tool (`sqlite3_rsync`), over the
  private network. A clone is a consistent snapshot and overwrites the
  worker's copy. No reconciliation exists in this state.
- **Takeover.** The node that takes over serves with the clone it has. It
  never waits for proof that the clone is complete. An elected node never
  gives up the job because of doubt about its data.
- **Cost accepted by the operator.** In rare cases a reminder fires twice or a
  message is answered twice, because the old primary acted in the last
  interval before it failed.

The vault, the private skills tree and the Claude memory folder are files with
several writers. They sync with the existing file-sync tool (ADR-047 §5).

### 2.5 The return of a node, and reconciliation

Each node keeps the file of its last completed clone, sent or received.

When a node returns after another node served as primary:

1. It compares each of its databases with that kept file, in Nucleus's own
   code over the two files (package S10: SQLite's `sqldiff` compares two
   files with no common base, needs a key option for tables without an
   integer key and skips the full-text tables in its default build; it
   stays a cross-check in tests).
2. **No difference:** it clones from the current primary and reports that it
   may be primary again.
3. **A difference:** those rows are changes the current primary never
   received. The node reports "not allowed to be primary". The changes go
   into the current primary's database through Nucleus's own write code,
   never by copying a file over it:
   - **rules first**, per kind of record: a fired reminder stays fired, a sent
     message stays sent, other rows are kept from both;
   - **then an agent** for the rows no rule covers. It applies only decisions
     that can be undone and logs each with its evidence;
   - what the agent cannot decide goes to the operator, once.
4. When nothing is left, the node clones from the current primary and reports
   that it may be primary again. Its old file is kept until then.

The current primary serves during all of this. If it fails while the other
node is not yet reconciled, that node serves anyway (§2.4), and the same steps
run in the other direction later.

### 2.6 WhatsApp

Each worker has its own linked device of the bot's account. A device connects
only while its node is primary, except for a bounded, receive-only worker
connection once a week (D-S9.1, configurable). That exception has all
application and decoded-message handlers disabled, takes no send permit and
has no send path. It closes without logging the device out. Each machine's
credentials stay on that machine and are never cloned or synced.

At takeover the primary connects and handles live and offline batches in
message-time order through the same handlers. The shared seen-message and
sent-message records suppress messages already answered. A message older
than 24 hours (or without a reliable timestamp) starts no turn and gets no
reply; it is recorded for the dashboard (D-S9.2). Diagnostic scripts with
their own connection run only on the primary with its bot stopped (D-S9.3).

### 2.7 What is deliberately absent

- The cluster runs under the workspace user.
  The decider trusts a node's key, and the reporter runs as the workspace
  user. A session of that user that is manipulated could send false reports;
  it could already read the settings and write the databases. The command sandbox limits configured work pipeline builds and tests.
- No change log on tables, no forwarded writes, no lease renewed by a
  majority. The outage path of package S2b is a lease renewed by every other
  node (unanimity, not a majority), used only while the decider cannot be
  reached; a missing peer leads to the strict case, never to a node that
  holds the job on a majority.

### 2.8 The network watchdog

A standalone root service on the homelab, independent of Nucleus
(`tools/netwatch/`). It checks real internet and switches to the next saved
link after repeated failures. It is installed before everything else in §6.

### 2.9 Messages to the operator

Sent by the node that is primary at that time, over WhatsApp, each once per
problem:

1. a node's return has been blocked by reconciliation for more than one hour
   (the message names the node);
2. a node needs an action only the operator can do (link its WhatsApp device,
   renew a key);
3. the first node of the list has been down for more than one hour.

A problem ends only after fresh evidence has kept its condition clear for
a hold. Each kind defaults to one hour; `problem_clear_hold` on the decider
sets each action kind, blocked return, first-down and no-primary separately.
`[swarm] decider_outage_clear_hold` sets the continuing primary's outage
notice hold, also one hour. A recurrence inside that hold uses the same
key. Changing counts, times or producer episode IDs cannot change an open
problem's key. An availability action on a node accounts for the same
cause's later first-down condition; it produces no second notice.

The decider sends one optional dashboard phone notification (Web Push) per
report outage. After `no_primary_after` (default ten minutes) without a
working report it says what it knows: it receives no report from any node,
or that no node reports working when nonworking reports still arrive. Both
compiled texts add: if Nucleus still answers on WhatsApp, a node is serving
and only the decider connection is affected. After every process start,
the decider first waits the stored validity plus grace used for naming
(or the maximum validity when unknown), then a full `no_primary_after`
window. Its own downtime never counts as node silence.

The S2b continuing primary separately sends, once per outage after thirty
minutes on peer promises: "The decider cannot be reached from any node;
Nucleus continues on {node}." The two channels do not suppress each other.
This is the one exception to one message per problem: if every inbound path
to the decider breaks while it can still send push and a primary continues,
the operator can receive both true halves of the same situation. Neither
party can know whether the other delivered; suppressing one on that guess
could hide a real problem, which is worse than this second message.

The public decider's optional push material and the consequence of control
of that machine are specified in §2.2. No external notification application
is integrated; Web Push uses the browser vendor's standard push service.

Takeovers, returns, repairs and reconciliation results go to the dashboard's
history only.

## 3. Capacity: intake and runs

### 3.1 Intake

Everything that arrives passes intake: the operator's words on WhatsApp, the
dashboard and a terminal session; an issue with the configured label in a
selected repository; an alert, such as a watched service that stopped
answering; a scheduled job.

- **Rules** assign everything that states its origin: an issue goes to its
  repository's engineer, an alert to the profile that owns the service, a
  scheduled job to the agent it names.
- **A model** reads only the operator's own free words, where no rule can know
  the domain. It returns a short structured answer: the kind of work (a reply,
  one task, a run), the target profile, the level (§4.1). Code accepts it only
  if the profile exists and the action is in that profile's allowed list.
- Text from outside (an issue, a mail, a web page) is never an instruction.
  The hidden-content check of ADR-036 stays.

### 3.2 A run

There is one mechanism for engineering work. An issue starts a run; a small
issue is a run with one item.

1. **Plan.** The lead, an agent with the repository's engineer profile, splits
   the goal into items with their order and dependencies. For each item it
   names the level (§4.1). For the run it proposes the result mode (§3.4).
2. **The operator decides once,** on that plan. After that the run reaches him
   only when it is blocked or finished.
3. **Build.** Each item is one or more tasks in the item's own clone, placed
   on a node with free capacity (ADR-047 §2). Several items run at the same
   time on several nodes.
4. **Join.** The lead joins finished items into one integration branch. An
   item must build before it is joined. No other check runs per item.
5. **Test and review.** The repository's tests and one review run once, on the
   joined branch. Testing is code that runs the repository's test commands,
   not an agent.

### 3.3 Roles inside a run

Each role is a prompt and a permission profile on top of the repository's
engineer, which brings the repository's knowledge and skills.

- **lead:** splits, orders, joins, decides that a run is blocked;
- **builder:** implements one item in its own clone;
- **reviewer:** reviews the joined result. When two vendors are available, the
  reviewer is not the vendor that built.

### 3.4 The result of a run

A setting per repository, and a proposal per run in the plan:

- **merge:** Nucleus merges the joined branch into the main branch;
- **branch:** the joined branch stays, committed and not merged;
- **draft pull request**, as ADR-036 does today.

Code forces **branch** when a run touches installation: the job manifest, the
generated units, the install scripts, or database migrations.

### 3.5 Before and after a merge

All of these must pass before a merge, and no agent can override them:

- the tests pass on the joined branch;
- the review has no open finding rated high;
- the secrets check passes.

**A merge never changes a folder that a live system runs from.** Nucleus
merges in its own clone and pushes to the repository's remote. The live
Nucleus changes only through a generation install (ADR-043), which builds,
tests itself, watches for a period and installs the previous build again by
itself if a check fails. For a repository whose host deploys on every push, a
merge is a deployment; the same gates are its only protection.

### 3.6 Where the operator starts and follows a run

WhatsApp in plain words, the dashboard, a terminal session, or a labelled
issue. All call the same command. The dashboard has a page per run: the plan,
each item with its node, runner and model, the state of the join, the result.
WhatsApp gets at most three messages per run: the plan is ready, the run is
blocked, the run is finished.

### 3.7 Services

A watch list of services. A listed service that stops answering becomes an
intake event (§3.1). Its engineer gets a task to diagnose it and may do what
its permission profile allows without root. The operator gets one message only
if the task ends without the service back. Repairs that need root come later,
as a separate root program with a fixed list of actions and its own review.

### 3.8 Where the two halves meet

- Only the primary runs intake and dispatch. They are control jobs (§2.3).
- A worker keeps running its task whoever is primary and reports the result to
  the node that is primary at that time.
- Every outward step of a task goes through the send gate (§2.3).
- At a takeover, the new primary learns of the running tasks from its cloned
  task database. A task started in the last interval is reported by its worker
  and adopted.

## 4. Models, runners, skills

### 4.1 Levels

Each item names one level:

| Level | Work | Runs on |
|---|---|---|
| lead | splitting, joining, deciding | the two main vendors only |
| hard | difficult or risky items, and every review | the two main vendors only |
| simple | the rest | a low-cost provider when one is configured, otherwise a main vendor |

### 4.2 One table of models

One table says which runner and model each level uses, with its fallbacks.
Nothing else in Nucleus names a model: no bot, no job, no profile.

- Every pin in the table has a reason and a review date. On that date it
  becomes one needs-you item.
- A level that has run on its fallback for more than 7 days becomes one
  needs-you item.
- Each provider's model list is read once a day. A full comparison (the lists,
  public benchmark entries, Nucleus's own record of which items passed the
  join and the review per model) runs once a month and when a provider adds a
  model. It reaches the operator only when it recommends a change.

**Runners.** Nucleus starts sessions in more than one program behind the one
`Session` / `SessionPool` interface (CLAUDE.md Rule 4): the two main vendors'
coding agents, and a third program that reaches low-cost providers. The same
interface is where a harness of Nucleus's own would be put later.

**Providers.** A provider or model whose terms allow training on the
operator's content is never used. The table lists the allowed models per
provider. The number of sessions at once per low-cost provider is a setting
that starts at one.

### 4.3 Usage guard

One provider's weekly limit is protected, because the operator's own sessions
use it. Runs may start a new task on that provider only while the week's usage
is below a ceiling that rises with the week. Default points, with a straight
line between them: 30% at the start, 70% at half the week, 95% at 12 hours
before the reset, 100% after. Above the ceiling, builder work goes to another
provider or waits; the lead and the reviewer of a run that is already going
continue. The protected provider and the points are settings. The operator's
own sessions are never held back.

### 4.4 Skills

- **Loading.** Every agent gets a shared set of skills plus the skills of its
  own profile. Each skill is stored once. A profile has a list of skill names,
  and the folder a session loads is built from that list when the session
  starts.
- **First version.** All skills stay shared. Nucleus records which profile
  uses which skill, and the lists are made from that record later.
- **Learning.** A learned skill or knowledge change is applied without the
  operator's accept when: it passes the skill format check; it is committed in
  the private skills repository, so that it can be undone; and a change that
  later causes a failed item is reverted by itself and reported once. The
  needs-you list shows only a learned change that failed its check.
  **Amended by the C10 fix round (2026-11-19).** The source of a learned
  change cannot be proven, so by default every skill change waits for the
  operator (`[agents] auto_apply_private_skills`, default off, turns the
  automatic path on for patches; a new skill always waits). Only knowledge
  a profile learned from its own work applies by itself, into an automatic
  knowledge file that only that profile's pipeline sessions load; the
  operator's accept moves it into the accepted knowledge. No automatic
  change may change frontmatter or add a command or import line. The
  needs-you list has one line per kind with the number of waiting changes.
  Details: CLAUDE.md Rule 11, `docs/ADR-049-implementation-notes.md`.
- **The operator's own sessions** get the shared skills and, inside a
  repository, that repository's engineer skills. One flag loads everything.

## 5. Consequences

- A takeover needs no vote, no copy protocol and no forwarded write. Its new
  code is the decider, the reporter, the role switch, the send gate, the clone
  job and the reconciliation step.
- The public machine becomes a single point for *changing* the primary, not
  for running Nucleus.
- A worker can be up to one clone interval behind. Duplicates are possible in
  that interval and are accepted.
- No person reviews a change before a merge. The three gates of §3.5 and the
  generation install carry that weight.

## 6. Build order

Nothing is installed on the live system before step 5.

1. The network watchdog on the homelab (§2.8), with its own acceptance test.
2. A test instance of this branch on the homelab: its own folder and settings,
   a copy of the live databases taken once, and no real outward action
   (messages go to a file; mail, GitHub, backups, the vault and DNS are off or
   point at scratch targets). Its checks, fixed in advance: the units install
   and start from the job manifest; a reminder fires; a reminder that starts a
   session works; the dashboard loads; a backup and a restore into a scratch
   folder work; the node daemon gives a task to the Mac and gets the result;
   the delete guard lists a deletion and checks its token on retry. The operator decides from a report
   that the list is passed.
3. The capacity half (§3, §4) on the test instance.
4. The takeover (§2) on the test instance. Automated runs use a fake WhatsApp
   endpoint. The acceptance test uses a muted group with the operator's real
   number: remove the primary's network, see the takeover, send a message,
   bring the primary back, see the reconciliation and the return, with no
   outage and at most one notice. It must pass three times in a row.
5. The live move: the homelab becomes primary and the Mac a worker.

Each work package gets one review and one fix round. After that the acceptance
test decides, not another review.

Later, each as its own project: repairs with root actions, automatic rollouts
across nodes, a join procedure for a new node, a computed usage reserve, the
cleanup of build folders, a second decider, a harness of Nucleus's own.

## 7. Open facts at the time of writing

None of these is a decision. Each is to be answered before the package that
depends on it.

Answered on 2026-11-17, from documentation and from the code at this commit:

- **Phone notifications (§2.9).** Web push works for a page installed on the
  phone's home screen, with permission given by a tap, and a separate server
  that holds the key can send while the dashboard is down. Not confirmed: a
  hostname that resolves only on the private network. To be tested on the
  operator's phone in §6 step 2.
- **Reading the week's usage (§4.3).** The coding agent gives its status line
  the used percentage and the reset time of the weekly limit, updated with
  each reply. Nucleus records it from every session it starts.
- **WhatsApp after a device was offline (§2.6).** Undelivered messages are
  kept for up to 30 days. The library delivers messages that arrived while
  offline under a different type than live ones, so the takeover code must
  process that type too, with the already-answered check. Per linked device
  this is proven only by the acceptance test of §6 step 4.
- **Runners at this commit (§4.2).** Sessions start in one coding agent only;
  the second vendor is used for one-shot reviews. There is no single interface
  over the session code. The runner interface is new work in Rust and in
  TypeScript.
- **Skills per profile at this commit (§4.4).** A profile's skills are a list
  of names put into the prompt as text. Sessions in the workspace get the
  whole private tree; engineer and area sessions in other folders get none.
  The use of a skill is recorded as a date in the skill's file, with no
  profile. Loading per profile and the use record are new work.
- **The test instance (§6 step 2).** Three outward actions have no switch at
  this commit and must be guarded: the connectors of the Claude login (mail,
  calendar), which the instance's sessions must start with disallowed; the
  bot leaving old groups at start; the memory folder shared by path. A
  redirect of the operator's DM to a group does not exist and is a small
  change in the outbound target code.
- **The manual move of ADR-047.** It is its own module, and its hooks reach
  the restore gate, the backup and generation alerts and several scripts.
  Removing it is a package of its own.

Still open:

- The time one `sqlite3_rsync` run takes on the real databases (§2.4).
- Whether a session's skills folder can hold links (§4.4). The test stops at
  a trust screen that only the operator may answer.
- Which headless or SDK use of the main vendor's subscription is covered by
  the plan. CLAUDE.md Rule 4 says none; the vendor's current pages may say
  otherwise. To be confirmed before the runner work; Rule 4 stands until then.

## 8. Why not the earlier design

The earlier design chose the primary by a majority vote among the workers and
a voter. That choice worked. What failed was around it:

- The copy was built from nothing: a change log on every table of every
  shared database, a sender, a receiver, reconciliation rules. Most defects
  were there.
- A node that was elected and doubted its data gave up and waited. That left
  no primary for hours. Here an elected node always serves (§2.4).
- A primary that could not renew its lease with a majority stopped. With one
  worker's cluster process off, the primary depended on the voter for every
  renewal. Here a primary with working internet is always seen (§2.2).
- Separate OS users and root helpers were added in the same step. They are
  absent here (§2.7).
- It was installed on the live system first. Here every step is proven on a
  test instance (§6).

## Verification

Per package, in the implementation notes. The acceptance tests of §6 steps 1,
2 and 4 are the checks that decide.
