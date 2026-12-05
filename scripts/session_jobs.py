"""Reconnectable commands on a running named workspace's private job socket."""
import argparse
import json
import socket
import struct
import sys
import time


VERBS = ("job-start", "job-run", "job-status", "job-logs", "job-cancel")


def arguments(subs, name_arg):
    for verb, help_text in zip(VERBS, (
        "start a job and print its ID", "start a job and follow its output",
        "show job state and output counts", "read retained stdout and stderr",
        "cancel the job and wait for its terminal state",
    )):
        parser = subs.add_parser(verb, help=help_text)
        if verb in ("job-start", "job-run"):
            parser.add_argument("--timeout", type=int, metavar="SECONDS")
        parser.add_argument("name", type=name_arg)
        if verb in ("job-start", "job-run"):
            parser.add_argument("command", nargs=argparse.REMAINDER)
        else:
            parser.add_argument("job_id")
        if verb == "job-logs":
            parser.add_argument("--follow", action="store_true")


def read_exact(stream, count):
    data = stream.read(count)
    if len(data) != count:
        raise ValueError("job controller disconnected")
    return data


def request(path, op, **params):
    data = json.dumps(dict(op=op, **params)).encode()
    with socket.socket(socket.AF_UNIX) as client:
        client.connect(str(path))
        client.sendall(struct.pack(">I", len(data)) + data)
        with client.makefile("rb") as stream:
            status, size = struct.unpack(">II", read_exact(stream, 8))
            out = read_exact(stream, size)
            size, = struct.unpack(">I", read_exact(stream, 4))
            err = read_exact(stream, size)
    if status:
        raise ValueError(err.decode(errors="replace"))
    return json.loads(out)


def observe(path, job, follow):
    offsets = {"stdout": 0, "stderr": 0}
    ends = None
    while True:
        page = request(path, "read", id=job, **offsets)
        if ends is None or follow:
            ends = {name: page[name + "_bytes"] for name in offsets}
        for name, offset in offsets.items():
            start = page[name]["offset"]
            if start > offset:
                print(f"litevm: {name} truncated, skipped {start - offset} bytes", file=sys.stderr)
            data = bytes(page[name]["bytes"])[:max(0, ends[name] - start)]
            if data:
                stream = getattr(sys, name).buffer
                stream.write(data)
                stream.flush()
            offsets[name] = start + len(data)
        if all(offsets[name] >= end for name, end in ends.items()):
            if not follow or page["state"] != "running":
                return page["exit_code"] if follow else 0
            time.sleep(0.05)


def begin(args, path, instance):
    """Resolve the instance and submit mutations under the shared lifecycle lock."""
    if not path.is_socket():
        raise ValueError("job service unavailable; build a current libkrun seed")
    if args.op in ("job-start", "job-run"):
        if not args.command or not args.command[0]:
            raise ValueError("provide a guest command")
        timeout = args.timeout
        if timeout is not None and not 1 <= timeout <= 2147483:
            raise ValueError("timeout must be 1..2147483 seconds")
        state = request(path, "start", argv=args.command, timeout_ms=timeout and timeout * 1000)
        job = state["id"]
    else:
        prefix, sep, job = args.job_id.partition(".")
        if not sep or prefix != instance:
            raise ValueError("unknown job ID for this workspace instance")
        if args.op == "job-logs":
            return path, job, None
        state = request(path, "cancel" if args.op == "job-cancel" else "status", id=job)
    state["job_id"] = f"{instance}.{state.pop('id')}"
    return path, job, state


def finish(args, path, job, state):
    # An output consumer can block indefinitely. Never retain a workspace lock here.
    if args.op == "job-logs":
        return observe(path, job, args.follow)
    while args.op == "job-cancel" and state["state"] == "running":
        time.sleep(0.02)
        state = request(path, "status", id=job)
        state.pop("id")
        state["job_id"] = args.job_id
    if args.op == "job-run":
        print(json.dumps(state), file=sys.stderr, flush=True)
        return observe(path, job, True)
    print(json.dumps(state))
    return 0
