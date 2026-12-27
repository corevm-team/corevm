# Operations monitoring

## Inspect a series

Open **Operations → Operations overview**. Search by resource ID, scope or metric. Multiple words narrow the results. If the filter hides open alarms, clear it to see them. Select a warning to focus its series. An acknowledged alarm can remain open after a reading returns to the typical range.

Expand **History** for five-minute buckets or choose the last 24 hours or seven days for hourly summaries. The current hour can be incomplete. Use the arrow keys on the slider to inspect minimum, mean and maximum values. The text view lists every interval with samples. A break in the chart marks a missing bucket.

Refresh manually or enable the 15-second interval. The next interval starts when the last request finishes. A failed refresh marks the snapshot stale and hides its forecast. The displayed age belongs to the retrieved snapshot. Reopen an expanded history to fetch newer buckets.

Use the authenticated cluster API. Read `GET /api/operations` for the controller clock, available sources and series. Match a series by `scope`, `target_id` and `metric`. Use its numeric `id` with `GET /api/operations/history?id=1&bucket_s=300&limit=144`. The ID can change after retention expires. Rediscover it on 404. Invalid ranges return 400.

History returns ascending UTC Unix seconds and min, max, avg and count per occupied time bucket. Choose raw seconds (0, default), 60, 300 or 3600. The newest 1 through 720 buckets are available, with a default limit of 144. Empty buckets are omitted. Raw, one-minute and five-minute queries use the latest 720 observations, about two hours at a ten-second cadence.

### Hourly retention

Use `GET /api/operations/history?id=1&bucket_s=3600&limit=720` for up to 30 days of hourly history. The portal also offers 24-hour and seven-day views. SQLite retains at most 720 UTC hours per series including the current partial hour. Each bucket starts at the Unix hour containing the accepted observation, independent of local time zones or daylight saving. Counts include only accepted samples. The average is the sum divided by the count. Combine hours by weighting each average by its count. The first and last hours may be incomplete.

The limit selects occupied buckets. For a strict 24-hour or seven-day view, also filter by UTC hour relative to the controller clock. Gaps remain empty. A shorter response may reflect missing measurements or an upgrade. Installation seeds ops_hourly once from valid retained ops_points within the window. Already evicted observations cannot be recovered. The controller updates aggregates in the same transaction as the measurements. Hourly summaries never feed the anomaly or forecast model.

Reads exclude expired hours immediately. Existing collection transactions prune the indexed hourly table. A series unseen for a day can be removed once its hourly history expires and no alarm remains active. An active alarm preserves its series identity while hourly retention continues to apply.

| Scope | Metric | Evidence |
|---|---|---|
| host | ram_used_pct | 100 × (total − available) / total from a fresh host report |
| host | cpu_usage_pct | Linux CPU time between two reads of `/proc/stat`, excluding idle and I/O wait. Guest time is counted once. A measured zero is valid. The first reading, a reset, a gap beyond 30 seconds or an older agent without `cpu_usage_valid` supplies no sample. |
| cluster | ram_used_pct | Sum used RAM divided by sum total across all registered members. A partial poll produces no cluster point. |
| vm | running, uptime_s | Current assigned host only. Running is binary. Uptime is recorded while running. The agent reports configured RAM and a CPU placeholder, both excluded. |
| coresan | used_pct | Highest observed utilization across all bound members. Requires fresh online CoreSAN reports matching cluster, SAN node, volume UUID and name. Shared capacity is never summed. |
| corenet | link_used_pct | Requires a measured link percentage from CoreNET via monitoring::link_utilization. The source remains unavailable until confirmed samples arrive. |
| vgpu | active_sessions | Only active shared runtime sessions returned by existing admin allocation reads. Admin only. This is an opportunistic observation. Quotas and fallback values provide no utilization evidence. |

### VM reassignment

VM history follows the VM ID across hosts. A VM report must match the assignment both at the start of polling and inside the final collection transaction. A change between those checks causes a gap until the next eligible report. Both checks use host IDs. They cannot distinguish a return to the same host within one round. This filter applies only to monitoring.

The first accepted state at a UTC second wins. Later reports at or before the latest timestamp of either VM metric cannot update just one metric. A stopped VM contributes zero to running and no uptime observation. The last uptime remains historical and ages from its original timestamp. A newly started guest can report a smaller uptime. Hours retain observations from both owners when each was eligible. No earlier samples are rewritten. Neither state nor uptime triggers a capacity alarm. Host telemetry continues independently.

The oldest contributing receipt time dates a combined sample. A source is available when it has at least one fresh visible series. Check individual series for missing targets. A never-observed target may have a missing row or no row. Repeated, older, future, invalid and more than 30 seconds late timestamps or values outside the percentage range cannot create a fresh point. No gaps are filled. Missing counts estimate skipped ten-second intervals over the latest 36 observations, capped at 36. A missing row with no observation reports one missing measurement. For opportunistic sources, inspect age directly.

## Interpret warnings

Check last_ts, age_s and status before using value. A percentage sensor missing two expected ticks (25 seconds with scheduling tolerance) reports missing and drops its forecast. After 30 seconds any series is stale. A gap of at least 25 seconds starts a new percentage window. Late readings cannot bridge the gap or refresh an already expired forecast. Reopening the database derives age from the last accepted timestamp. Alarm state and acknowledgement persist. Non-percentage series describe state only. Percentage series must accumulate at least 12 fresh readings spanning 110 seconds before evaluation or recovery can begin. The latest point is compared with the median of up to 35 preceding observations. The bounds extend by the larger of three percentage points and 4.5 × 1.4826 × median absolute deviation. An observation outside those bounds or at 100 percent is anomalous. The reference stays fixed through a sustained anomaly to avoid treating it as normal.

For host and cluster RAM usage, only the upper bound triggers a capacity warning. A drop below the typical range relieves pressure. The chart retains both statistical bounds. To separate a downward step from routine changes, the controller applies the same median and deviation rule to consecutive changes. A negative step below that range suspends the old forecast immediately. A rebound to the pre-step level before the third reading lets the original trend continue. Otherwise the new trend needs at least 12 observations over 110 seconds from the step. The three normal observations required for alarm recovery are counted separately. The opening cause and acknowledgement remain visible during recovery. Raw history and hourly totals are unchanged.

For an in-range sample, forecasting needs at least 12 observations spanning 110 seconds. The Theil–Sen slope is the median of all pairwise changes divided by elapsed seconds. The lower slope quartile must be positive. The current fitted level is the median of the observations projected to last_ts with that slope. Divide remaining headroom to 100 percent by the slope to obtain lead_s. Add lead_s to last_ts for the projected UTC crossing. The API reports slope_per_hour in percentage points per hour. Earliest and latest estimates use the upper and lower slope quartiles. They express sensitivity to trend variation and have no probability guarantee. Forecasts beyond one day are suppressed. A null latest_s means the slower estimate exceeds that horizon. Within one hour status becomes forecast. A CPU or link crossing indicates possible saturation. Validate demand and recent changes before acting.

## Handle an incident

Three consecutive abnormal or imminent readings open one alarm per series. A single spike can be visible in status without a triggered alarm. A gap of 15 seconds or more interrupts confirmation. An operator or admin can use `POST /api/alarms/{id}/acknowledge` with the alarm ID. Acknowledgement persists through restart. Three subsequent normal readings clear the alarm. Missing data cannot clear it. A recurrence reuses the alarm ID and resets acknowledgement.

The [heartbeat cycle guide](operations-cycle.md) explains how to distinguish the reason an alarm opened from the current condition.

Each transition writes one local operations event and a completed operations.evaluate task with the observation and analysis. No webhook, email or remediation is issued. Review the existing alarms, events and tasks APIs for the history of transitions. A failed transition rolls back the sample transaction. Check the controller log for Operations sample failures.

Run `cargo test --offline -p vmm-cluster -j 1 monitoring:: -- --test-threads=1` for deterministic, guest-free checks. The router test uses the controller routes and an in-memory database. It covers the overview, history and alarm acknowledgement.
