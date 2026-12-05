# Named workspaces

After setup, use the same checkout for each command. This example creates a private writable disk, writes a file in the guest, then reads it after a fresh boot.

```sh
scripts/litevm create notes
scripts/litevm start notes
scripts/litevm status notes
scripts/litevm exec notes -- sh -ec 'echo first > note'
scripts/litevm stop notes
scripts/litevm resume notes
scripts/litevm exec notes -- cat note
scripts/litevm stop notes
scripts/litevm fork notes draft
scripts/litevm start draft
scripts/litevm exec draft -- sh -ec 'echo revised > note'
scripts/litevm stop draft
scripts/litevm delete draft
scripts/litevm delete notes
```

Names contain 1–64 lowercase ASCII letters, digits, underscores or hyphens and start with a letter or digit. Lifecycle commands print JSON. The `workspace_id` stays with the disk. Each successful `start` or `resume` returns a fresh `instance_id` after the guest is ready. `exec` runs in `/workspace`, streams guest output and returns the command's exit code. After a clean stop, files persist and processes end. Each fork gets its own ID and disk with the parent's saved files.

Fork and delete require a stopped workspace. Delete permanently removes that workspace's files. Conflicting operations report busy. Workspaces default to `out/workspaces` in this checkout. Set `LITEVM_WORKSPACES` to use another local APFS directory. Keep the absolute kernel and initrd paths in each machine record available across boots. For a stock seed outside the default location, use `create NAME --seed PATH`.

## Reconnect to a job

With a named workspace running, start a command and keep its `job_id`. Each of the following commands can run in a separate terminal. Use the same workspace store in each terminal.

```sh
job_id=$(scripts/litevm job-start --timeout 60 notes -- sh -c 'echo started; sleep 30; echo done' |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["job_id"])')
echo "$job_id"
scripts/litevm job-status notes "$job_id"
scripts/litevm job-logs notes "$job_id" --follow
scripts/litevm job-cancel notes "$job_id"
```

Copy the ID to the other terminal before running `job-cancel`. For foreground use, `job-run` accepts the same options as `job-start`. It prints the initial JSON record to stderr, streams guest stdout and stderr separately, and returns the guest exit code. Closing the reader leaves the job running. A second client can follow it with `job-logs --follow`, which also returns the terminal code. Without `--follow`, `job-logs` prints a snapshot and returns zero on a successful read.

`job-status` and `job-cancel` return JSON. While a job runs, its state is `running` and its exit code is null. A completed command reports `exited` with its original code. A guest deadline reports `timed_out` (124), cancellation reports `cancelled` (137), and a supervisor failure reports `failed` (125). Cancellation waits for the job's PID namespace to finish, including descendants that changed process session. Repeated cancellation returns the recorded outcome.

Each stream keeps its latest 65,536 bytes. Status includes total and dropped byte counts per stream. A reader that misses bytes receives a truncation message on stderr. Order is preserved within each stream. An instance retains up to 64 jobs, including completed ones. Stop and resume to start a fresh job history. A clean stop expires job IDs. These commands require a current libkrun guest seed on the pilot Mac.

## Recover after an interruption

Run `scripts/litevm recover` at startup to reconcile the store, or `scripts/litevm recover notes` for one name. Both return JSON. Each named command also checks the target's disk and instance before using it. A busy entry can be retried. Recovery has no background sweeper.

After controller loss, `recover` lists retained job IDs and the path to the disk. Use `job-status NAME JOB_ID` to read the last confirmed outcome. An `interrupted` job has a null exit code. The guest may have finished between its last report and the loss of the controller. With a current seed the controller journals submissions before dispatch, saves outcomes before acknowledging clients and samples outstanding jobs every 250 ms. A submission whose acceptance was never confirmed carries `admission: unconfirmed`. Older job-capable seeds retain acknowledged results only. Killing a CLI reader leaves the controller and VM running.

The guest disk quota comes from the seed profile (4 GiB by default, including filesystem overhead). Each instance admits 64 jobs including completed jobs and retains the latest 65,536 bytes of each stream per job in guest memory. Controller loss ends access to those streams. The host keeps one small status receipt per admitted job plus at most one pending submission. Interrupted byte counts are the last persisted observation. Receipts remain with a disk marked for inspection.

A new start records the workspace, disk and runtime directory identities. The kernel holds the disk lease while the controller or its VM bridge owns the disk. Recovery checks the live socket peer. A failed start can be retried when the controller proves the VM never launched. After launch, automatic reuse requires a confirmed clean shutdown. Stopped legacy workspaces acquire ownership metadata on their next mutation. For a running legacy workspace without ownership evidence, stop it cleanly with the CLI that launched it. An `inspection` result preserves the files at the reported path for offline inspection. Recovery never mounts or repairs an uncertain disk.

Interrupting the startup client leaves an already launched guest booting independently. Run `scripts/litevm status notes` and retry while busy. The controller gives the guest 15 seconds after launch to become ready. If the guest stalls, the controller stops it and leaves the disk available for inspection. When running, use `exec` or `stop` normally. If stopped, retry `start`. Named startup checks the host sandbox protocol before recording prelaunch proof. Rebuild incompatible binaries with `scripts/setup-local`. Old unversioned prelaunch records are ambiguous even after rebuilding.

If the controller or host crashes after handing off the disk, or a legacy launch is ambiguous, keep the original. On a verified offline workspace, `scripts/litevm recover notes --copy-image /tmp/notes-recovery.ext4` exports the disk to a new file outside the store under an exclusive lease. Use ext4 tools on the copy to inspect or repair it and extract files into a fresh workspace. Unflushed guest writes may be missing. Existing destinations are preserved.

Recovery finishes an interrupted publication or deletion when it can prove ownership. Incomplete staging and conflicting identities are reported for inspection. For a deletion that may be retried after a lost response, use `scripts/litevm delete notes --workspace-id ID` with the ID from create or status. The retry succeeds if the name is absent and rejects a replacement with a different ID.

Abandoned sockets are eligible for removal one hour after recovery first records the interruption. Pass `recover --expire-after SECONDS` to change the eligibility threshold for that invocation. Zero makes owned sockets immediately eligible. The runtime directory and individual sockets must still match their ownership records. Disks have no automatic expiry. Workspaces use local APFS and assume a trusted operator with exclusive administrative control of the store.
