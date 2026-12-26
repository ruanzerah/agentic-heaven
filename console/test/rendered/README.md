# Optional rendered Console test

From the repository root, point the launcher at a trusted, already built native
Console executable:

```sh
CONSOLE_BIN="$PWD/native/target/debug/console" sh console/test/rendered/run.sh
```

For the browser credential migration alone, pass `token-upgrade` to the same
launcher. This case seeds two synthetic legacy storage keys on a loopback
origin, loads the actual Console HTML there and checks that only the project
selection remains. It does not require an MCP server.

This is separate from the Rust integration tests (`native/tests/console.rs`). It requires a Linux host with unprivileged
user and network namespaces, Bubblewrap, `timeout`, `xvfb-run`, Xvfb, xauth,
Mesa and `electron44` on the Arch Linux `/usr` layout. Run as a regular user.
The script does not download dependencies. If namespaces or the renderer
sandbox are unavailable, the test must fail. Keep both enabled.

Bubblewrap clears the environment, mounts the executable and test inputs
read-only, and provides private temporary storage, a fresh home and loopback
only. Electron uses an in-memory partition per identity and restricts requests
to the current local Console origin. X11 ownership and missing D-Bus warnings
can appear inside the namespace. Check the exit status and final sandbox line.

Two fixed-project instances reject each other's synthetic access tokens with
HTTP 401. The workspace operator can select both projects. During the switch
from Atlas to Ledger and back, the test holds ticket responses at the browser
until it verifies the new banner and an empty visible ticket list. After each
release, only the selected project's `T-0001` title and description may appear.

The workspace test also populates Status, an approval selection, an expanded
artifact, chat history, a draft and the project editor. It checks the DOM in
the same JavaScript turn as the selection click. In both directions it holds
the new Status response, cancels it to simulate a network failure, then retries.
The old ticket, PRs and counters must stay absent while waiting and on error.
The retry must show the selected project's ticket, PR list and six counts.
Switching projects discards unsent chat and project edit drafts.

The creation test holds the project list refresh after a successful registration.
Without user intervention, Harbor becomes active. During Summit's refresh the
operator selects Ledger. After releasing the response, the test checks that
Ledger stays active, no stale selection announcement appears, Summit is listed
on refresh and the ticket view still shows Ledger's `T-0001`.

The local MCP fixture serves both tickets. This exercises native Console and
the rendered UI; orchestrator authorization and ticket mutations require
separate tests.
