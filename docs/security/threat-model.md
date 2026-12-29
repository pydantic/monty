---
description: "Which defects in Monty are security vulnerabilities and which are bugs: the trust boundaries, what your application must handle and how reports are scored."
---

# Monty threat model

This document sets out which defects in Monty are security vulnerabilities.
[ARCHITECTURE.md](architecture.md) is a technical breakdown of the security of the sandboxed interpreter.

## Trust boundaries

### What Monty supplies and guarantees

Monty is made up of the interpreter and its worker runtimes, the pool clients, the mount table and the language bindings.
Monty has a [capabilities architecture](architecture.md#what-secure-means-here), including
[mounts](architecture.md#mounts-and-the-os-callback) and [host object
policies](architecture.md#host-objects-and-classes).
In particular, Monty aims to be "correct-by-construction": agents are not able to exploit it because they are not given
the language-level vocabulary to express the exploit.

Only the following setups are robust for production, with the guarantee that sandboxed code cannot make a host-side
component crash or exceed a documented bound (see [resource exhaustion](architecture.md#resource-exhaustion)):

- Using the Monty interpreter with a subprocess pool to isolate the worker (Rust, JS, Python)
- Using the remote client with a trusted server (Rust, JS, Python)

The following setups have the access guarantees of the language-level sandbox, but not full guarantees against aborts,
out-of-memory or timeouts:

- The in-process `monty` crate and the `monty` CLI give no guarantee against aborts, out-of-memory or timeouts.
- A WebAssembly worker has weaker memory and crash isolation (see [crash isolation](architecture.md#crash-isolation)).

### What an attacker can supply

- Python code fed to a session, and everything it computes: values returned to the host, arguments to host functions and
    OS calls, exceptions and printed output.
- The contents of an unmodified snapshot; a snapshot written by Monty that is provided in full and that is unedited.

### Your application code (your responsibility)

- Host functions, host objects and the `os` handler, which run with your process's authority (see [your own
    callbacks](architecture.md#your-own-callbacks)).
- Which directories you mount, and with which mode.
- The limits you configure, and discarding a session after one fires.

### External data and systems (your responsibility)

- Any remote server other than Pydantic's that a remote pool connects to (see [remote
    workers](architecture.md#remote-workers)).
- Where snapshots are stored, and their integrity before loading (see [deserializing
    snapshots](architecture.md#deserializing-snapshots)).
- The `monty` worker binary you resolve (see [pin the worker binary](architecture.md#pin-the-worker-binary)).
- The contents of mounted directories.

## What we treat as a vulnerability

An advisory, and its CVE, is for a documented security boundary that a realistic attacker can break.
Other defects are bugs, raised as public issues and fixed in public pull requests, whoever finds them.
A report that needs the attacker to control something Monty trusts is invalid.

A report is a vulnerability when all four hold:

1. The control is one of [Monty's guarantees](#what-monty-supplies-and-guarantees) in a published release.
1. Monty's code breaks it in a configuration the documentation supports.
1. The attacker reaches it with input they can supply; see [What an attacker can supply](#what-an-attacker-can-supply).
1. The consequence reaches outside the sandbox: the host's files, environment, network, processes or credentials,
    another session's data (including later sessions on the same worker), or host-side resources past a documented
    bound.

### Raise as a vulnerability

Report these privately, as described in [SECURITY.md](https://github.com/pydantic/monty/blob/main/SECURITY.md).

- **Sandbox escape**, however Monty runs:
    - reaching a host file, environment variable, socket, process or native code the application did not grant
        ([architecture](architecture.md#what-secure-means-here));
    - any access outside a mount ([mounts](architecture.md#mounts-and-the-os-callback));
    - a host object exposing anything its policy does not allow, including through an attribute that shadows an
        allowed name ([host objects](architecture.md#host-objects-and-classes));
    - undefined behaviour reachable from sandboxed code, with or without a working exploit
        ([security-critical parts](architecture.md#the-parts-that-are-most-security-critical));
    - an unmodified snapshot that, once restored, reaches anything the restoring checkout did not grant
        ([snapshots](architecture.md#deserializing-snapshots)).
- **Host-side crash or exhaustion** ([resource exhaustion](architecture.md#resource-exhaustion)):
    - a value the sandboxed code shaped that crashes the client or bypasses its decode budget;
    - `request_timeout`, the CPU supervisor limit, `max_total_sleep_secs`, `max_suspensions`, a mount's memory limit or
        the pool's capacity not holding;
    - host-side conversion or mount work out of proportion to its input;
    - an unmodified snapshot that, once restored, runs under a looser host-side limit than the stricter of its saved
        limit and the restoring checkout's ([snapshots](architecture.md#deserializing-snapshots)).
- **Malicious worker messages.** Any host-side exploit reached by a worker sending malformed frames or breaking the
    protocol's rules.
    Where a report first needs control of the worker, [the score](#how-we-score) reflects that.
- **Information disclosure.** A host path, host environment value or another session's data reaching the sandbox
    unasked.
- **Remote transport.** A remote pool accepting a certificate it should refuse
    ([remote workers](architecture.md#remote-workers)).

### Raise as a bug

Open a public issue for these.

- **Crashes and exhaustion that stay inside the worker**, past `max_memory`, the recursion limit or a duration limit
    included, and worker panics and aborts.
    If you run Monty in-process, without a separate worker subprocess, crashes are a bug but not a security vulnerability.
- **A memory leak or Rust panic** that cannot lead to undefined behaviour.
- **Documentation** that promises more than the code does, and examples or snippets that misuse an API.
- **CPython divergences** not recorded in [limitations](../limitations/index.md).
- **The repository's CI, `Makefile` and developer scripts.**

### Invalid (engineered outside the trust boundary)

These need the attacker to control something Monty trusts.

- **Tampered trusted inputs:** a remote server other than Pydantic's, a replaced `monty` binary
    ([pin the worker binary](architecture.md#pin-the-worker-binary)), or modified snapshot bytes.
- **What the application grants:** host functions, host objects and mounts run with the authority the application
    chose ([your own callbacks](architecture.md#your-own-callbacks)).
- **Dependency vulnerabilities**, which belong to that project; a bypass of a Monty check built on one is still ours.
- **Releases other than the latest.**

When unsure, report privately.

## How we score

We score advisories with CVSS 3.1 for the library itself, following [FIRST's guidance for software
libraries](https://www.first.org/cvss/v3.1/user-guide#3-7-Scoring-Vulnerabilities-in-Software-Libraries-and-Similar):
we score the reasonable worst-case deployment and state that assumption in the advisory.
An application can rescore for its own deployment.

- **Attack Vector.** Network (`AV:N`) when the vulnerable code processes input a session receives from outside its
    process: the code it runs and the host values passed into it.
    Server applications commonly pass such input to Monty straight from the network, and the vulnerable code is part of
    the component that receives it ([FIRST's attack vector
    considerations](https://www.first.org/cvss/v3.1/user-guide#3-10-Attack-Vector-Considerations)).
    Local (`AV:L`) when the attacker needs local access: the filesystem, another local process, or a loopback-only
    service they reach from the machine itself.
    A remote web page that reaches a loopback-only service through a user's browser is Network (`AV:N`) with `UI:R`.
    Adjacent (`AV:A`) when the attacker needs a position on the same network segment.
- **Privileges Required** is the access the attacker must hold.
    An attacker who must be a signed-in user of the application holds `PR:L`.
    An attacker who must write the application's code, configuration, mounts, host functions or snapshot store already
    holds the impact, so that report is not a vulnerability.
- **User Interaction** is an action by someone other than the attacker, such as visiting the attacker's page.
    An option the application enables is neither a privilege nor an interaction: we score the configuration that is
    vulnerable.
- **Attack Complexity** is High when success depends on conditions the attacker does not control, such as a particular
    cloud provider's network or winning a DNS race.
- **Scope** changes only when the impact reaches beyond the sandbox's own authority, such as the host reached from the
    sandbox or a file outside a mount.
- **Impact** is what the report demonstrates in the assumed deployment, not the worst case of its class.

We settle each metric from its definition, not from the severity label it produces, and apply no minimum severity.
A member of Pydantic's security team reviews each score before the advisory is published.
