# Monitoring during a heartbeat round

The cluster controller accepts an observation only from the VM's assigned host. Duplicate VM IDs on the same host are ambiguous. A missing or ambiguous observation does not add a point. Only running guests supply uptime. The agent's configured guest RAM and CPU placeholders do not represent guest utilization. CPU and memory histories in the fleet test refer to the host, with a separate weighted memory series for the cluster.

The controller batches running state and uptime in groups of up to 256 series. The transaction spans all groups, capacity evaluations, local events and evaluation tasks. Each accepted timestamp inserts one point and can evict one old point at the 720-point limit. A regular interval extends the stored gap-free sample count up to 36. After a gap the controller rechecks the previous 35 timestamps until the gap leaves the window. Failed rounds roll back together. No sampling frequency changes are required.

## Reproduce the short SQLite comparison

Run the following command from the workspace with the test dependencies available.

```sh
cargo test --locked --offline -p vmm-cluster -j 1 fleet_timing -- --ignored --nocapture --test-threads=1
```

For a reference run, apply only the test and development dependency changes to the earlier collector. Compare both runs on the same machine and profile. Each case uses in-memory SQLite, one host and 100 or 500 simulated VM reports. A full analysis window precedes five untraced rounds and one statement-counting round. Each round is followed by 50 ms of sleep. The timer measures the cycle inside the controller's exclusive database section. It excludes time waiting for the mutex, network latency and disk synchronization. The trace feature is enabled only for tests.

## Incident details

Read `alarm.reason` as the name recorded when the active incident opened. While the alarm is triggered, `alarm.current_condition` describes the latest evidence. An imminent crossing can progress from forecast through anomaly to saturation at 100 percent. A missing, stale or warming state leaves the alarm open. Recovering means normal readings are accumulating toward confirmation. The third confirmed normal reading clears the alarm and current_condition becomes null.

Transitions within one open incident preserve its ID and acknowledgement. Only opening and clearing produce an event and evaluation task. Read the opening task for its original forecast and observation. The current series may already have changed.
