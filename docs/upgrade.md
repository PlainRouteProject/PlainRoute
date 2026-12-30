# Live binary upgrades on Linux

Use `upgrade` to replace a running Plainroute executable while keeping the same HTTP, HTTPS and optional admin ports. Use `reload` to change configuration. Both the running and replacement binaries need the live upgrade protocol introduced in v0.4.0. Moving from v0.3.x requires a normal restart or a rolling deployment.

## Before the handoff

- Run both processes with the same effective user ID, in the same Linux network namespace, using the same configuration path. Give the service a dedicated user. Processes with that identity can control the instance.
- Keep the expanded configuration identical, including includes and environment substitutions. Keep referenced resources such as certificates and token files stable during the handoff. Their contents are read again by the replacement.
- Share the ACME cache between processes. The replacement needs a valid cached certificate for each automatic domain before the old process releases its ports.
- Disable HTTP/3 and layer-four TCP or UDP forwarding for this procedure. Instances with those listeners require a restart or rolling deployment.
- Provide enough file descriptors and memory for both processes while connections drain. Arrange for the supervisor to track the new foreground process and avoid automatically restarting the old process when it exits. Use the normal service deployment procedure if your supervisor cannot do this.

## Start the replacement

Stage the executable alongside the existing binary. For an instance already running with `/etc/plainroute/plainroute.conf`, run these commands under the same service account.

```sh
/opt/plainroute/new/plainroute check /etc/plainroute/plainroute.conf
/opt/plainroute/new/plainroute upgrade /etc/plainroute/plainroute.conf
```

The second command stays in the foreground. The old process continues serving while the new process verifies the configuration and adopts copies of its listening sockets over the local control channel. The assigned port is preserved even for `listen 127.0.0.1:0`. The replacement prepares workers and waits up to eight seconds for at least one healthy server in each named pool. The old process allows 15 seconds for the whole handoff.

After the readiness acknowledgement, the new process accepts traffic and handles control commands. The old process finishes active requests within the configured `timeout shutdown` period. Connections that exceed that period are closed. Existing connections stay with the old process, including long-lived streams. In-memory caches, counters, rate-limit state and upstream connections start fresh in the replacement.

## Verify and recover

Check the listening addresses and make an HTTP request to your application from another terminal. If you have configured a readiness endpoint, check it too. Confirm that the old PID exits after draining and that the replacement stays up.

A configuration mismatch, an invalid listener, or a startup failure before readiness aborts the handoff. The old instance retains its listening sockets. Check stderr, correct the failure and retry. After the handoff, restoring the previous compatible binary requires starting that binary with `upgrade` against the now-running instance. If no instance is running, start one with `run`.
