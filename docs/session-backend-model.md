# LG Buddy Session Backend Model

This document defines the current desktop session backend model.

The goal is to unify providers semantically, not mechanically.

For the broader map of systemd, lifecycle, desktop, and command-entrypoint
events that consume these semantics, see
[runtime-event-handler-map.md](runtime-event-handler-map.md).

GNOME, native Wayland, and future backends do not expose the same APIs or the same
event richness. LG Buddy should not force them to look identical at the
transport layer. Instead, the `session` module defines:

- the canonical event meanings LG Buddy cares about
- normalized observations with source identity and observation time

Source modules own their provider-specific connection or process, validation,
polling, and translation into that shared contract. The runner selects sources,
owns worker lifetime and inactivity timing, and dispatches policy.

## Design Rules

1. `session` owns semantics.
2. Source modules own provider-specific runtime mechanics and mapping.
3. Missing provider observations stay missing.
4. LG Buddy does not invent synthetic provider behavior just to fill gaps in the
   interface.
5. Auxiliary input sources belong to the session runtime, not desktop backend
   modules.

That means a source can omit `WakeRequested` without being treated as
incomplete. No source-facing capability object is needed when runtime behavior
does not consume it.

## Canonical Events

These are the semantic events the runtime should reason about.

| Event | Meaning |
| --- | --- |
| `Idle` | The backend reports the session/display has become idle. |
| `Active` | The backend reports the session/display is active again after an idle period. |
| `WakeRequested` | The backend explicitly requests the display be woken. |
| `UserActivity` | The backend can observe user activity before it emits a normal `Active` transition. |
| `BeforeSleep` | The backend reports that the system is about to suspend. |
| `AfterResume` | The backend reports that the system resumed from suspend. |
| `Lock` | The backend reports that the session should lock or has locked. |
| `Unlock` | The backend reports that the session should unlock or has unlocked. |

### Event Notes

- `Active` and `Unlock` are not the same thing.
  - Some backends can report an active display transition without a session
    unlock event.
- `UserActivity` is earlier and weaker than `Active`.
  - It exists for native desktop adapters that can expose fresh activity before
    the desktop emits its normal active/wake signal. GNOME + Mutter is the
    current production example.
  - It can also come from auxiliary activity sources owned by the session
    runtime, such as gamepad input that the desktop does not classify as
    activity.
- `WakeRequested` is optional.
  - Some providers expose an explicit wake request.
  - Others only expose idle/resume transitions.
- Lock state is an optional cross-cutting Linux source, not a prerequisite of a
  selected desktop backend. The shared session runtime observes the resolved
  graphical logind session's `LockedHint` when available. Initial or changed
  `true` maps to `Lock`; `false` maps to `Unlock` only after a prior locked
  state. Unlock is informational and never requests screen restore.

## Source adapter contracts

The [native runner](../crates/lg-buddy/src/session/runner/native.rs) uses
the [source contracts](https://github.com/Staphylococcus/LG_Buddy/issues/372)
for activity and inhibition. One GNOME worker handles Mutter, ScreenSaver
and SessionManager. It supplements push observations with idle measurements
when the engine requests them.

The runner constructs one `SourceAdapter` per source, takes the selected
capability handles and hands the source to one worker. `run` consumes the
source. On shutdown the runner disconnects the queue, cancels requests,
sets the stop flag, wakes parked workers and joins them. The adapter owns
protocol connections, reconciliation and recovery.
Facades share handles without starting or stopping the source.

| Source | Push activity | Pull activity | Push inhibition | Pull inhibition |
| --- | --- | --- | --- | --- |
| GNOME | Yes | Yes | Yes | — |
| Wayland | Yes | — | — | — |
| Gamepad | Yes | — | — | — |
| PowerDevil | — | — | — | Yes |
| KWin | — | — | — | Yes |

An absent handle means the source lacks that capability. Each handle reports
its own availability through a local read. Explicit desktop selection limits
desktop activity only. For example, Wayland activity can coexist with GNOME
inhibition even when Mutter cannot supply activity.

### Observation and request delivery

The adapter serializes observations from its protocols and sends one
`AdapterUpdate` per reconciled change on the runner's channel. It includes a
`SourceId`, the original monotonic `observed_at` and any activity, inhibition
and wake changes. The runner applies all fields before asking the engine for
a decision. An omitted field preserves the previous contribution. Explicit
`Unavailable` reports loss of the corresponding capability.

- Activity carries `Active`, `LastActiveAt(Instant)` or `Unknown`, plus `Push`
  or `PushWithPull`. A usable source can have an unknown reading. A mode
  change alone carries the same activity state with the new mode.
- Inhibition carries the source's observed `InhibitionStatus`. The inhibition
  facade owns honoring preferences and permission to blank.
- Wake events distinguish independent input, provider activation and provider
  wake requests. A measurement alone does not request restoration.
- The engine supplies the idle observation interval. Push activity handles
  accept a one-shot request for independent input at or after `not_before`
  and cancellation. Continuous streams can keep publishing normally.

Pull handles accept a `PullRequest` without blocking the caller on protocol
I/O. The adapter checks cancellation and reconciles a fresh measurement through
the same path as push. It publishes any changes before completing the request
once on its reply channel. An unchanged measurement or a failed attempt still
completes. Cancellation discards obsolete results.

### Activity facade

`session/activity.rs` implements the [Activity facade](https://github.com/Staphylococcus/LG_Buddy/issues/373).
The runner supplies the selected activity handles and calls `apply` for each
source update. Each source has one current reading. A fresh measurement can
move that source's last active time earlier without changing other sources.
`evaluate(now)` takes the latest time across sources. It uses `now` for
`Active`, the reported instant for `LastActiveAt`, and no time for `Unknown`
or an unavailable source. It reports native availability separately. A quiet
desktop can still observe input. Gamepad input contributes a timestamp but
cannot establish desktop availability.

`evaluate` and `query` select the same available pull handles in
`PushWithPull` mode, including those with an unknown reading. A query
starts one asynchronous batch. `take_query_result` returns the outcomes
once all participants reply. The runner consumes published updates before
evaluating the result. The adapter owns failure counting and reports
`Unknown` when it invalidates a reading. Cancelling or replacing a batch
signals its adapters and discards its reply channels.

`apply` forwards each wake directly with its source, kind and original
observation time. The facade keeps no wake queue. A single input watch
spans available push handles. The first independent input at or after
the requested instant fulfills the watch. The facade cancels all current
registrations, including the reporting source's, because that source can
queue input before the runner replaces the watch.
Early input and provider events still reach the engine. Explicit cancellation
leaves ordinary observation streams running.

### Inhibition facade

`Inhibition::from_capabilities` accepts the runner's inhibition handles
for [#374](https://github.com/Staphylococcus/LG_Buddy/issues/374). The runner
owns source startup and shutdown. It calls `apply` even when the user
bypasses inhibition. `maintained()` reports the observed push contributions.
`blocks_blanking()` applies the honoring preference to those contributions
for activity scheduling. Neither read starts a PowerDevil or KWin query.

At the automatic blanking deadline, `can_blank(now)` checks the preference,
push state, fresh pull results and release delay. A changed push status
cancels a pending check. An unchanged refresh preserves it. The facade
compares unavailability reasons using the same 512-character limit it
uses for diagnostics.

Inhibition adapters use `request.publish` for each observation before
completing a pull. One pull can report both owner loss and a new owner's
inhibition. The facade tracks how many updates each source has published
and how many the runner has delivered, including across pull replacement.
The request number links each reading to its pull. Only the first reading
can follow an interruption between requests. The runner applies later
readings in publication order, so a single pull can also establish a
confirmed release.

When honoring inhibition, the gate waits for the runner to apply all
published readings before returning a verdict, even if a replacement
check fails or the handle becomes unavailable. Failure removes the source's
denial for that check and preserves any earlier release deadline. Cancellation
discards the verdict. If it interrupts a measurement, the next clear
reading counts as recovery.

Only a source's transition from `Inhibited` to `Clear` starts the delay,
using the observation time. Absence, loss and recovery cannot start it.
The gate leaves the engine's denied deadline intact.

### Inactivity scheduling

The runner applies each update to both facades before calling
`InactivityEngine::observe_update` once. It passes the changed Activity
evaluation, the Inhibition facade's `blocks_blanking()` result when inhibition
changes, and any wake with its original timestamp. A new evaluation replaces
the previous estimate. Accepted input and eligible provider events retain their original
times even if a later measurement moves the estimate earlier or removes it.
The engine uses monitor startup only when it has no activity timestamp.
A measurement can place the last activity before startup.
Loss of all native sources suspends automatic blanking and measurements.

`time_until_action` reports the next deadline. At a blanking deadline,
`observe_deadline` checks all current Activity contributions locally before
consulting the final gate. Ongoing push activity can keep the screen on
even when inhibition cancelled a query. When Activity needs pull and maintained
inhibition allows blanking, the engine requests a measurement halfway
through the remaining interval. It skips the local evaluation at that point.
The minimum spacing is one second or a tenth of the timeout, whichever is
shorter. For a 300 s timeout, a query at 150 s that reports 100 s idle puts
the deadline at 350 s and the next query at 250 s.

The runner reconciles `activity_requests()` with the facade. It supplies
the configured idle interval, starts one batch when `query_pending` becomes
true and cancels outstanding work when it clears. After applying published
observations, the runner calls `complete_activity_query` with the reply time
and the facade's evaluation function. The engine evaluates all current
contributions at that instant, even for an unchanged or failed reply.
This accounts for ongoing push activity without starting another query.
The engine ignores replies after cancellation. Only `can_blank()` authorizes
automatic blanking at expiry.

The engine requests independent input from the automatic or DPMS blank
instant, or from one second after lock. The runner must arrange this watch
before dispatching the screen action. When the ownership marker indicates
a pending restore at startup, the runner requests input from the start
instant. Activity keeps that request for sources that become available
later. Measurements alone cannot restore the picture or change the
power-off countdown. The countdown starts when blanking succeeds.

## Runtime Contract

The runner uses one bounded channel for adapter updates, logind events,
DPMS and diagnostics. Sources publish directly into that queue before
completing a query. If the runner cancels a query while its publisher waits
for space, the queue discards that reply. The runner still applies every
observation that entered the queue before cancellation. It drains the queue
before evaluating a reply or acting on a deadline. It attributes gamepad input to
`AuxiliaryInput` and native desktop wakes to `DesktopSession`.

In automatic operation the runner starts GNOME/Mutter and
native Wayland adapters once. Each adapter owns discovery, subscriptions,
validation and reconnection, including interfaces that appear after startup.
Explicit `gnome` and `wayland` configurations restrict activity to that source.
The compatibility `detect-backend` presentation remains until #218; its single
reported value does not select the automatic runtime's source set.

The runner keeps 64 ordinary queue slots and reserves one bounded batch at
the tail. When all slots fill, the batch accepts desktop wakes and GNOME push
updates. This lets the shared GNOME worker publish an inhibition change and
rearm Mutter while the runner waits for the TV. Pulls, locks and DPMS events
keep their ordinary queue positions.

Within each uninterrupted burst of wakes, the runner keeps the latest timestamp
per source and kind and processes wakes in timestamp order. When the batch
reaches 64 observations, the runner preserves the first wake burst and the
change that ends it. This keeps the initial restore decision intact while
the latest wake timestamps set the idle deadline. The runner retains whole
updates in arrival order for availability, pending check cancellation and
inhibition history, including the observations that distinguish release from recovery.
The inactivity engine decides how each observation affects policy. Overlapping
reports do not extend a deadline beyond their observation times or repeat a restore.
The engine retains valid input history across connection failures.
Connection handles, owner changes and obsolete protocol objects stay private to
each adapter. Input received during setup is delivered immediately without a
separate readiness gate in the collector.

The runner owns one inactivity deadline. Loss of one source leaves the others
running; loss of all native activity sources suspends automatic idle blanking
until an adapter can observe activity again. This policy queries each adapter's
current `ActivityStatus`; that assessment never authorizes or rejects an event.
A quiet usable adapter remains available. Availability, bounded failure reasons
and the last activity time form runtime diagnostics.
Gamepad input, explicit lock and post-blank power-off
remain independent. Reconnection itself does not count as input. Worker shutdown
cancels quiet connections and joins their threads.

The built-in swayidle process adapter has been removed. User screen daemon
startup converts a saved `screen_backend=swayidle` to `auto` locally, preserving
the idle-blanking preference and credentials. Runtime/backend overrides and new
settings writes accept only `auto`, `gnome`, and `wayland`. Raw legacy recognition
remains in config assessment and migration; it does not authorize runtime use.
Disabling built-in idle blanking keeps the passive session service and other
GUI/CLI features available. User-managed external idle automation can invoke the
public screen commands; see the [user guide](user-guide.md#external-idle-automation).

### Independent inhibition and the blanking gate

An adapter can supply activity, inhibition, or both. Each capability independently
uses push or pull according to its source. Activity observations stay in the
activity path. The native monitor starts GNOME's push inhibition and PowerDevil/KWin
pull inhibition independently of the configured activity sources. The GNOME
push state informs activity scheduling. Only `can_blank()` authorizes
automatic idle blanking.

The inactivity engine invokes this Boolean gate only when its ordinary activity
deadline is due. A false result leaves the deadline and phase untouched. Explicit
lock, restore/ownership and post-blank power-off retain their existing semantics.
The runner checks deadlines after draining messages and waits up to 50 ms
for the next message. A denied deadline cannot cause a busy loop.

`Inhibition` owns the source sections, honoring preference, release delay and
pending pull work. The runner starts each adapter once. PowerDevil and
KWin each service one read at a time and retain only the latest pending
request. A new check replaces cancelled work even while an earlier D-Bus
call finishes. Each attempt has its own cancellation flag and each source
has its own reply channel. Input, activity availability changes,
logind sleep/resume or owner changes, configuration changes and shutdown discard
affected pending checks. When a desktop retries a connection and reports
the same failure, the runner preserves the current check, retry deadline
and release history. The logind observer supplies cancellation separately
from activity and never duplicates the lifecycle service's TV actions.

`can_blank()` performs no protocol I/O. Pending work returns false for that
attempt; completed failures remain neutral source contributions. Both sections
must allow and the configured idle timeout must have elapsed since the latest
observed release. Release timestamps come from adapters, not from aggregate
Boolean changes, so repeated clear checks, delayed delivery, absence and recovery
do not manufacture releases. Pull-only transitions between checks cannot be
reconstructed. A completed pull answer is consumed once; another attempt needs a
fresh query. Retries are limited to once per second after completion. Push source
changes invalidate pending work; refreshing an unchanged value does not.

`diagnostics()` returns the same evaluation as the most recent Boolean call,
including the preference, evaluated source contributions, pending work and
release deadline. A missing section means it was not evaluated on that call.
Diagnostics are separate from the inactivity engine's decision.

The running monitor publishes these observations through its existing session
D-Bus endpoint (`Session1.GetMonitorDiagnostics`). The endpoint retains policy
details for debugging the current idle attempt; activity/lifecycle cancellation
clears those evaluations.

The graphical report starts with a current snapshot. It reads activity and
scheduling fields from the running monitor, and separately queries GNOME,
PowerDevil and KWin for their current inhibition state. These bounded reads use
existing unique bus owners and do not activate services or feed results into
the monitor's policy. They run even when no idle evaluation is pending or the
honoring preference is disabled. Missing optional sources mean reduced coverage.

A separate Recent logs section contains timestamped service messages from the
current boot, newest first, including KWin setup. Each scope is limited to 40
entries and 16 KiB of captured output; report sections are capped at 8 KiB and
the whole report at 32 KiB. Credential-bearing lines and URLs are redacted.

### Portable configuration and legacy overrides

Fresh GUI and terminal setup use automatic discovery without a backend
question. Existing `auto` configurations remain unchanged. Saved `gnome` and
`wayland` overrides retain their behavior and are reported as
legacy overrides. Settings offers an explicit, confirmed switch to automatic
integration.
Setup itself preserves existing preferences.
Native activity is validated before switching when built-in idle blanking is
enabled. Failed service application restores the previous settings. Disabling
idle blanking permits the transition without native idle capability; optional
KWin inhibition never blocks it.

Normal CLI discovery (`settings list` and unqualified `settings describe`)
exposes public settings without `screen.backend` and does not resolve a backend.
The complete internal registry remains available to diagnostics, so hiding a
compatibility key does not hide an active legacy override from a support report.

Explicit legacy CLI commands retain their contract: `get` returns the effective
value, `describe screen.backend` identifies compatibility-only use,
`set` accepts `auto`, `gnome` and `wayland`, and `unset` removes the
override to restore `auto`. Mutation output, exit behavior and save-before-apply
semantics are retained. On service-apply failure the new value stays saved and
the command fails; repeating the same command retries application. This is a
compatibility operation, not the validated GUI transition with rollback.
`detect-backend` remains a hidden compatibility command with unchanged output;
neither it nor the explicit setting description resolves the composed source set.
Saved retired swayidle values remain visible as invalid raw configuration until
user daemon startup converts them. No resolved desktop choice is written on login
or source recovery.

[Declaratively managed keys](defaults-and-configuration.md#declaratively-managed-settings)
use the declared value ahead of saved/default and environment overrides; local
set/unset and GUI transitions reject those keys before application.

`inhibition.rs` defines `PushInhibitionAdapter`: its worker maintains one source's
state, and `evaluate()` returns a Boolean permission with matching diagnostics
without protocol I/O. `evaluate_push_inhibition()` combines these permissions:
every contributor must allow blanking, and diagnostics retain each result.

GNOME's inhibition capability requires only SessionManager. It subscribes
before querying `IsInhibited(8)` and refreshes that contribution on
`InhibitorAdded` and `InhibitorRemoved`. It validates the unique owner and
reconciles queued changes before publishing a snapshot.
While connected, it also refreshes after 30 seconds without a successful refresh
to correct drift when notifications are missed. Event-driven refreshes restart
that interval. These internal queries update the same maintained contribution;
they do not make GNOME a second pull contributor.

Only observed inhibition denies permission. Startup, absence and source loss
contribute no inhibitor. A healthy quiet subscription and an in-progress refresh
retain the last observed value; a completed read updates it. If reading or
monitoring fails, the adapter drops that source's contribution and retries.
Diagnostics retain the observation time, a bounded failure reason, and the last
observed inhibited-to-clear transition. Source loss and subsequent recovery do
not create an observed release.

`PullInhibitionAdapter::query()` performs a fresh source check on each call.
`evaluate_pull_inhibition()` queries every participating adapter, ANDs their
permissions, and returns the same section result and per-source diagnostic
shape as push evaluation. It runs on a worker; exclusive mutable access orders
requests without a separate request-generation tracker. Cancellation returns
no verdict. A completed result belongs to that attempt and cannot be reused to
authorize a later blank attempt. The facade consumes completions only for the
current attempt and joins the sections.

PowerDevil's capability lives in `sources/desktop/powerdevil.rs`. It opens a
session-bus connection per check, discovers `org.kde.Solid.PowerManagement`
without activating it, and queries `HasInhibition(4)` on
`/org/kde/Solid/PowerManagement/PolicyAgent` using the resolved unique owner.
It rechecks the owner before accepting the answer. No signals or background
worker are required to maintain its state. Cancellation is checked between
method calls and before completion; an in-flight call is bounded by the
transport's one-second timeout. The next request handles discovery/recovery.
Only diagnostic history survives between requests, recording inhibited-to-clear
transitions within the same owner's successful observations. Failed checks,
absence, cancelled in-flight checks and owner replacement break that continuity;
recovery does not manufacture a release. Failures and absence are neutral under
the same observed-inhibition rule as push. GNOME remains one push contribution.

The adapters read no preferences, apply no aggregate release delay, and send no
activity events or TV actions. Their facade owns that reconciliation.

`evaluate_inhibition_preference(&Config)` is a separate, pure section. It reads
the existing effective `screen_honor_idle_inhibitors` value and returns
`bypass_inhibition` with diagnostics identifying the honoring policy. Disabled
honoring (the existing default) returns `true`: bypass source restrictions and
release delay. Enabled honoring returns `false`: the reconciler must evaluate
both. This override must not be ANDed as a third source permission and never
makes a non-idle session eligible to blank. It depends on no source availability,
protocol I/O, activity state or release history.

CLI and GUI preference edits retain the existing persist-then-restart path for
`LG_Buddy_screen.service`. A successful restart replaces the process and its
pending attempts; the new runtime reads the new configuration. Apply failures
remain reported separately from saved values and use the existing retry path.
The preference evaluator retains no state. The facade consumes the loaded policy
and `configure()` cancels any pending attempt before changing the preference or
release delay. Old completions cannot become authoritative under a new policy.

### PowerDevil route coverage

The query delegates policy to PowerDevil, including activation delays, filtering
and user overrides; LG Buddy does not count requested inhibitors or separately
interpret logind's list. The following table records upstream source tracing;
subsequent live checks are documented in the
[desktop validation record](desktop-session-validation.md).

| Application route | Relationship to the effective screen-policy query |
| --- | --- |
| PowerDevil `AddInhibition(4, ...)` | Direct screen-policy contribution; suppressed requests are excluded. [Policy implementation](https://github.com/KDE/powerdevil/blob/c075216f737a47b1979e2c0b679ed597ac8ea131/daemon/powerdevilpolicyagent.cpp#L549-L588) |
| KDE portal `Inhibit` with Idle flag `8` | Translates to PowerDevil policy `4`. Suspend-only flag `4` translates to policy `1`, not screen inhibition. [Portal implementation](https://github.com/KDE/xdg-desktop-portal-kde/blob/9427f3bc8712532f4599dc54b19bd4975609d7f9/src/inhibit.cpp#L165-L182) |
| `org.freedesktop.ScreenSaver.Inhibit` in Plasma | KScreenLocker forwards the request to PowerDevil `AddInhibition(4, ...)`. [KScreenLocker implementation](https://github.com/KDE/kscreenlocker/blob/4f8927000c3f5c5caa52f775580487b5c782132a/interface.cpp#L46-L68) |
| logind `idle` inhibitors | PowerDevil imports qualifying `block` inhibitors, excluding its own; LG Buddy consumes the resulting policy. [Import/filter implementation](https://github.com/KDE/powerdevil/blob/c075216f737a47b1979e2c0b679ed597ac8ea131/daemon/powerdevilpolicyagent.cpp#L423-L501) |
| `org.freedesktop.PowerManagement.Inhibit` | PowerDevil maps this to session interruption policy `1`; it does not by itself inhibit screen policy `4`. [FDO connector](https://github.com/KDE/powerdevil/blob/c075216f737a47b1979e2c0b679ed597ac8ea131/daemon/powerdevilfdoconnector.cpp#L84-L93) |
| Native Wayland idle inhibitor | KWin feeds this into its own input idle-inhibitor set. This is a separate path; PowerDevil coverage is not established. [KWin implementation](https://github.com/KDE/kwin/blob/b3e286c172bb9df7ee8ba8f1ef3a8ca21a8c770f/src/idle_inhibition.cpp#L58-L81) |

These are version-specific source findings, not a promise that every application
uses a covered route. The [desktop validation record](desktop-session-validation.md)
documents subsequent live checks and confirms that native-only mpv inhibition
does not reach PowerDevil. The separate [KWin source](kwin-integration.md)
queries the effective native inhibitor set when its plugin is available. Idle-notify remains
an activity protocol and is not used as an inhibition query.

## Provider Map

This is the current mapping for the known backends, with implementation status called out explicitly.

| Backend | Idle | Active | WakeRequested | UserActivity | Lock/Unlock | Timing and execution |
| --- | --- | --- | --- | --- | --- | --- |
| GNOME | Observed but not authoritative | Yes | Yes | Yes | Optional logind source | Shared runner owns the configured deadline over ScreenSaver and Mutter observations |
| Native Wayland | Observed but not authoritative | Resumed notification | No | Yes | Optional logind source | Shared runner owns the configured deadline using `ext_idle_notifier_v1` version 2 or newer |

## Provider-Specific Mapping

### GNOME

Current mapping:

| Provider surface | Canonical meaning | Current Rust Status |
| --- | --- | --- |
| `org.gnome.ScreenSaver.ActiveChanged (true,)` | Idle observation that cannot bypass LG Buddy's timeout | Implemented |
| `org.gnome.ScreenSaver.ActiveChanged (false,)` | `Active` | Implemented |
| `org.gnome.ScreenSaver.WakeUpScreen` | `WakeRequested` | Implemented |
| Mutter `WatchFired` for the current `AddUserActiveWatch` | `Active` and independent input | Implemented |
| Mutter `WatchFired` for the persistent `AddIdleWatch` | `LastActiveAt` from receipt time minus the requested interval | Implemented |
| Mutter `GetIdletime` on request | `LastActiveAt` from reply time minus the idle duration | Implemented |

Notes:

- GNOME activity requires GNOME Shell, `org.gnome.ScreenSaver`, and `org.gnome.Mutter.IdleMonitor`.
- One GNOME worker collects observations on a single session bus connection.
  The source exposes activity and inhibition handles across reconnects.
  The worker routes events, coordinates release and publishes updates.
  Its activity component decides when to request a watch or measurement.
  Mutter owns watch IDs and idle reads, ScreenSaver validates provider wakes,
  and SessionManager validates inhibition snapshots.
  At startup and reconnect, each capability reports its own readiness or
  failure as soon as the worker observes it. Neither waits for the other.
- The worker records watch status and validated SessionManager readings with
  their original timestamps. A pure function derives both contributions from
  that state. Each update carries only the fields for that observation.
  Input and provider wakes belong to one event. Later readings never replay them.
- The worker ignores signals with unsupported bodies and continues processing
  pending calls. On disconnect, it drains queued signals and the current
  watch registration reply in order. It stops polling idle reads, inhibition
  queries and cleanup replies, then reports both capabilities unavailable
  in one update before completing outstanding pulls. A queued Mutter owner
  loss invalidates its watch IDs and pending registration even during this drain.
  The worker retries with fresh subscriptions, owner lookups and new watches.
- A service failure affects only its own capability. GNOME activity works
  without SessionManager. With explicit Wayland activity, the GNOME worker
  subscribes only to inhibition and owner changes.
- The worker handles signals, Mutter watch registration and rearming,
  `IsInhibited` replies and SessionManager owner validation in one event loop.
  It tracks each request by its D-Bus serial and deadline and timestamps
  readings as they arrive. During Mutter recovery, the worker continues to
  reconcile inhibition while it waits for the replacement watch.
- The worker tracks ScreenSaver ownership for the life of the connection.
  At the first lookup, the first queued ScreenSaver ownership change identifies
  the previous owner for earlier wakes. Without a queued change, the lookup
  supplies that owner. The worker then applies changes in bus order, including
  across Mutter retries.
- After owner validation, the worker drains the messages already in the
  D-Bus queue without waiting for more traffic. An inhibitor change during
  the read or in that queue triggers a fresh query before publication.
  Owner replacement drops the old contribution before the worker reads the
  new owner, so recovery cannot imply a release.
- The worker registers a persistent idle watch at the engine's interval
  and a one-shot input watch. Both require nonzero IDs. The readiness
  probe uses the default interval and removes every watch it acquired.
  If Mutter gives up its bus name while the connection stays open, the worker
  asks the original unique owner to remove live watches before retrying.
  A local timeout ends the wait for registration. The worker keeps the
  request serial for cleanup until the owner replies or its connection
  closes. A late reply triggers removal of the returned watch on the original
  owner without delaying replacement watches.
- The first input consumes the one-shot watch. During ordinary activity the
  worker waits for idle before rearming. It makes no periodic idle reads.
  Only the current owner and watch ID can report input. Registration,
  measurements and inhibitor release never emit a wake.
- For an independent input request the worker reuses a live watch or arms
  one at the requested threshold, even while the runner waits for the TV.
  It rechecks the deadline before waiting for bus traffic so a service lookup
  that reaches the threshold adds no extra wait.
  Earlier input retains its receipt time and leaves the request pending.
- Confirmed inhibition switches activity to `PushWithPull`. Losing
  SessionManager leaves the activity mode intact. The engine decides whether
  and when to query. Each query first ensures the input watch covers the
  measurement. The first failed measurement retains the reading. A second
  consecutive failure sets it to `Unknown` without disabling input or
  inhibition. A successful reading resets the failure count.
- The worker reconciles observed inhibitor changes before accepting an idle
  reply. New input, cancellation or confirmed release supersedes the pending
  measurement. When a clear snapshot ends `PushWithPull`, including after
  SessionManager recovery, GNOME converts `Active` to `LastActiveAt` using
  the last observed input time. It keeps all other readings unchanged.
  The worker publishes `Push` and `Clear` together and ensures an input watch
  is live. Mutter's counter reset alone supplies no input event.
- When the runner's ordinary queue fills, the worker keeps the idle reply
  and its receipt time while it processes other D-Bus events. Unrelated
  signals never extend the retry deadline. The worker drains queued events
  before retrying publication without another idle read. It updates the stored
  reading only when the queue accepts the sample, so cancellation cannot
  leak it into a later release.
- LG Buddy owns the configured timeout value for this backend.
- LG Buddy owns one inactivity deadline. Desktop, auxiliary, active, and wake
  activity reports reset it; expiry after `screen_idle_timeout` triggers blanking.
- ScreenSaver idle cannot trigger blanking by itself; actual system display-off
  is handled separately by the [Linux DPMS source](#system-display-blanking-linux-dpms). ScreenSaver active and
  wake signals reset the same LG Buddy deadline and remain restore observations
  evaluated by screen policy.

### Auxiliary Activity Sources

Linux gamepad input is a desktop-independent auxiliary activity source. The
shared session runtime owns its lifecycle and feeds
`UserActivityObserved` into the same inactivity engine as the selected desktop
provider. Resulting runtime events retain the `AuxiliaryInput` source.

The gamepad source owns its device set internally. It performs an initial scan,
refreshes on Linux input-device add, remove, and change events, and periodically
reconciles in case an event is missed. Standard controller input is read from
evdev. Logitech G923 wheel and pedal activity has a narrow raw HID fallback for
hosts where those reports do not appear on the evdev node.

GNOME and native Wayland use the shared session runtime. The Wayland
provider owns only its connection, registry, seats, notifications, and activity
facts; it does not acquire gamepad responsibility.

### Session Lock State

Every enabled monitor backend also starts an optional system-bus observer for the
current graphical logind session. Session selection accepts only an active,
local `x11` or `wayland` session in a user class and owned by the current UID.
An explicit `XDG_SESSION_ID` is validated against those rules; without it, LG
Buddy requires exactly one matching session and refuses ambiguous candidates.

The observer resolves logind's current unique bus owner, subscribes to
`org.freedesktop.DBus.Properties.PropertiesChanged` from that owner for the
exact session, and reconciles the initial `LockedHint` before processing changes.
It watches ownership of `org.freedesktop.login1` and repeats session resolution,
subscription, and reconciliation when logind restarts.
A lock enters the existing blanked inactivity state and dispatches
`SessionLocked` from `LinuxLogind`, so configured-input, marker, sleep-phase,
and restore policy remain centralized in `screen.rs`. Unlock performs no screen
action. A lock-triggered blank starts a fixed one-second activity grace period.
Independent desktop or gamepad activity observed before the lock or inside that
period is ignored without canceling the pending timed power-off. At the grace
boundary, the first fresh independent activity can restore the picture while the
lock screen is still shown. The shared policy compares each sample's monotonic
observation time with the lock time, so delayed dispatch does not change the
decision. Provider wake/deactivation signals associated with unlocking do not
restore it; normal inactivity timing resumes from accepted fresh activity.

Known environment support follows whether the desktop or locker maintains
logind's `LockedHint` for the graphical session:

| Environment | Lock observation |
| --- | --- |
| GNOME Shell 40 or newer on Wayland or X11 | Supported |
| KDE Plasma 5.20 or newer on Wayland or X11 | Supported |
| niri built with D-Bus support and a valid `XDG_SESSION_ID` | Supported |
| stock sway with swaylock | Absent by default; `LockedHint` is not maintained |
| Hyprland with hyprlock | Absent by default; `LockedHint` is not maintained |

This behavior is opportunistic. If logind is unavailable or no eligible session
can be resolved, LG Buddy logs a diagnostic and continues ordinary idle/activity
monitoring. If the desktop or locker never updates `LockedHint`, no lock event is
observed and ordinary monitoring likewise continues unchanged. It does not use
desktop-name checks, logind lock-request signals, locker hooks, or a Wayland
session-lock protocol. The logind observer is not a backend eligibility or
selection requirement.

### Native Wayland

The native `wayland` backend requires `ext_idle_notifier_v1` version 2 or newer
and at least one advertised `wl_seat`. It monitors every seat, including
seats that currently advertise no input capabilities, using zero-timeout idle
notifications from `get_input_idle_notification`. Its `resumed` maps to desktop
activity; `idled` remains observational and cannot itself trigger blanking.
For this activity path, LG Buddy owns the inactivity deadline. Actual system
display-off is a separate blanking trigger from the
[Linux DPMS source](#system-display-blanking-linux-dpms).

Only `get_input_idle_notification` is used by this activity adapter. Idle-notify
does not supply an inhibition capability. The separate KWin plugin supplies
native inhibition without changing this activity adapter.

Seats are added and removed dynamically. Connection or dispatch loss, removal
of the bound notifier, or removal of the last seat causes the adapter to rebuild
its connection and subscriptions while other adapters keep running. Previously
published observations remain valid. Explicit selection does not enable another native source. Automatic
operation attempts both native interfaces without desktop-name selection.

### System display blanking (Linux DPMS)

Since 1.9.0, the native monitor independently observes actual system display-off
through `sources/linux/dpms.rs`. This differs from GNOME ScreenSaver idle and
Wayland idle-notifier `idled`: those activity-provider idle notifications
are not blanking authorities, while a validated Linux DPMS transition is.

The source polls `/sys/class/drm/card*-*/{status,dpms}` every 500 ms by default.
A known On → Off transition on any still-connected connector produces a
`SystemBlank` runner message with `EventSource::LinuxDpms`. Initial Off,
unknown/unreadable state, disconnect, repeated Off, and Off → On do not produce
a blank or activity observation. Connector-to-TV matching is not implemented;
any connected connector's transition can request TV blanking.

The runner feeds the observation into `InactivityEngine::observe_provider_idle`
and dispatches the existing screen-off policy before the configured inactivity
deadline. It does not consult the ordinary idle-inhibition gate: the system
has already turned the display off. Input checks, ownership, suspend coordination,
and successful-blank completion remain shared. Only a successful blank arms the
five-minute power-off grace period. Repeated blanks preserve that deadline, and
stale activity cannot undo a newer system blank. A DPMS On reading does not
restore the TV; accepted activity uses the existing restore policy.

This source runs with the enabled native monitor, not the passive session mode
used when `screen_idle_blank` is disabled. Detection requires readable DRM DPMS
state from the graphics driver and compositor. See the
[user guide](user-guide.md#desktop-screen-blanking-and-the-idle-timer) for timing
examples and user-facing limitations.

## Module Ownership

The code split is:

- `crates/lg-buddy/src/session.rs`
  - canonical events
  - normalized source observations
- `crates/lg-buddy/src/session/runner.rs`
  - source selection, worker lifetime, observation multiplexing, shared
    inactivity state, and policy dispatch
- `crates/lg-buddy/src/session/activity.rs`
  - bounded, identified contributions, observation ordering and source diagnostics
- `crates/lg-buddy/src/inhibition.rs`
  - push/pull contracts, source reconciliation, preference, release timing,
    cancellable checks and Boolean gate diagnostics
- `crates/lg-buddy/src/session/actions.rs`
  - action dependency assembly and native TV client ownership across compatible
    events; one-shot commands use the same assembly with a finite lifetime
- `crates/lg-buddy/src/session/gamepad/`
  - desktop-independent auxiliary input discovery and activity observations
- `crates/lg-buddy/src/sources/desktop/gnome/`
  - `source.rs` exposes the capabilities and runs the reconnect loop
  - `worker.rs` routes events and coordinates publication across capabilities
  - `activity.rs` coordinates watch requests and pull completion
  - `mutter.rs`, `screen_saver.rs` and `inhibition.rs` handle their respective protocols
  - `state.rs` reconciles observations without bus I/O
- `crates/lg-buddy/src/sources/desktop/wayland.rs`
  - native Wayland registry, seat, idle-notification, and activity mapping
- `crates/lg-buddy/src/sources/linux/dpms.rs`
  - observes connected DRM connector On → Off transitions independently of
    desktop activity; the shared runner owns TV blanking and delayed power-off
- `crates/lg-buddy/src/sources/linux/logind.rs`
  - system lifecycle mapping plus the optional current-session lock observer,
    including bus setup, session resolution, rebinding, and `LockedHint`
    translation

This keeps backend-specific details out of runtime policy and prevents each
backend from quietly defining its own semantics.
