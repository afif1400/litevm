# Product roadmap

Read the [architecture](ARCHITECTURE.md) for the current runtime and the [delivery plan](PLAN.md) for the proposed changes, test cases and release gates.

The first user is a coding agent on a developer’s Apple Silicon Mac. Its job starts with a known commit and ends with a patch the developer can review. Complete a real project task locally before widening the release. The maintainer will select the public repository owner and source license.

| Milestone | Functionality | Evidence required |
|---|---|---|
| Local pilot, available | Offline disposable VM per command, committed-tree import, private copy-on-write disk, pinned read-only base, non-root execution, timeout, concurrent isolated jobs, exit codes, JSON result and host-verified binary patches. | Run from the installed CLI, exercise failure alongside success, validate additions, deletions, symlinks and binary data in a second checkout, and preserve dirty host files. |
| 1. Use it on a real project | A versioned offline project profile, reproducible dependency preparation, a stable agent invocation and understandable failures for missing tools. The agent can edit a file, run an agreed repository test and submit the patch for review. | Pick a real developer task with the project owner. On the same commit and dependency lock, compare a failing test before the edit and a passing test afterward inside the guest. Apply the patch in a second checkout and rerun it. Record prerequisites for DB-backed tests separately. |
| 2. Reliable sessions | Expose named workspaces with start, status, exec, logs, cancel, stop, resume and delete. Build on the runtime’s stopped disk branches and streaming exec. Add resource limits, interrupted-run recovery, bounded retention and cleanup. | Restart the controller mid-job, cancel a child process tree, exhaust an agreed quota, and verify cleanup without touching other agents. Stop, fork and reopen two workspaces and verify independent edits. |
| 3. Installable open-source alpha | Clean install and uninstall, independently sourced and pinned runtime artifacts, versioned checksums, license and dependency notices, platform support statement, quickstart and an agent example. | A second developer on a second supported Mac installs from the proposed release using only the README, returns a verified patch and removes the runtime. Publish after the owner selects the name, license and GitHub destination. |
| 4. Agent integrations and policy | MCP tools for job lifecycle and patches, structured streaming events, project images and caches. Offer explicit network allowlists, scoped credential delivery and opt-in file grants as separate features. | Run a real agent client end to end. Test denied and granted access, cancellation, credential isolation and two concurrent jobs with different permissions. Keep the offline profile available. |
| 5. Broader runtime coverage | OCI image resolution and configuration, portable machine packs, checkpoint/restore, Linux/KVM support, HTTP and SDK integrations. Evaluate Docker/Compose compatibility, Windows and device support as demand and test hardware justify them. | Track each advertised behavior and host against the matching upstream case. Publish pass, failure and unverified results. Test a live checkpoint separately from a stopped disk branch. |

### Performance target

Keep the 2× goal per named, equivalent workload. Match compute, image contents, source revision, durability, permissions, cache state, checks and timing boundaries. Charge for preparation and report first-use separately. Track cold starts, ready exec, fork, concurrent bursts, job duration, resource usage and failure counts. Re-run the release CLI before publishing performance claims.

The scratch experiment on one Mac measured 2.85 s for Rust and 4.86 s for SmolVM over six paired rounds of the prepared Go workflow, a 1.70× speedup. Preparing identical standard-library caches paid back around job three on both runtimes. This workload used the research harness. The end-to-end agent CLI transfers a Git pack and has its own timing boundary. [Prepared samples](benchmarks/stdlib-cache-results.json) · [Empty-cache controls](benchmarks/stdlib-cache-empty.json)

### Release decision

Milestone 1 is the next deliverable. Use the local pilot to find real workflow gaps; prioritize lifecycle and packaging work needed for those users. Review the alpha scope after the first accepted agent-authored patch. The wider compatibility backlog can ship in later releases.
