# Security policy

## Reporting a vulnerability

Please report security problems privately, through GitHub's private vulnerability reporting:
[open a draft security advisory](https://github.com/droidc-dev/rookery/security/advisories/new)
(the **Report a vulnerability** button on the repository's **Security** tab). Don't open a public
issue, pull request or discussion for it.

Include what you can of:

- the affected version or commit,
- what an attacker can do, and from where (for example a crafted unit file, a `NOTIFY_SOCKET`
  datagram, a tmpfiles line or a D-Bus call),
- steps or an input that reproduce it.

You should get an acknowledgement within a week. We'll work out a fix and a disclosure date with you
in the advisory, and credit you in it unless you'd rather not be named.

## Supported versions

Fixes go to `main` and ship in the next release. Older releases don't get backports.

## Scope

rookery is a service manager that runs a guest's units without cgroups or namespaces, as an
unprivileged user (see droidc-dev/droidc). Problems in how it parses unit files and other input,
starts, tracks and signals processes, or handles credentials and file descriptors passed over its
sockets are in scope. Isolation that rookery doesn't claim to provide (it is not a sandbox) is not.
