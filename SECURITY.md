# Security

To report a problem, use **Security → Report a vulnerability** when
available or contact the maintainer privately. Do not publish credentials,
raw logs, ticket data or reproductions with real data in issues.
Include the version, component, impact and how to confirm the fix in an
isolated environment. Revoke exposed credentials immediately.

This software assumes a trusted operator. Keep MCP, OpenBot and
model-proxy on private networks. Use distinct tokens per role, project and
environment. The agent process executes project code and receives access
to the development database. Use disposable data. Do not give the agent
host access, GitHub App keys or production secrets.

For projects from different owners, use separate installations, credentials,
networks, volumes and caches. The current Compose shares the source cache
between processes. A read-only mount still allows reading.
Do not use the stack as a public service for multiple clients.

External contributions must run only on disposable hosted runners, without
secrets. Keep the review-publication credential out of the environment that
analyzes the diff or executes PR code. Before publishing,
confirm the reviewed base and head and link the review to the SHA with `commit_id`.
