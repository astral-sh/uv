# Security policy

Please make sure to review our [org-wide Security Policy] as well.

[org-wide Security Policy]: https://github.com/astral-sh/.github/blob/main/SECURITY.md

If you believe you have found a vulnerability that is in scope for the project, please contact us
through GitHub's Private Vulnerability Reporting feature.

If you think uv's stance in any of the areas below can be hardened, please file an issue for a
new feature.

## Attacker model

uv is a Python package manager. As such, it performs many operations that require
full external trust, e.g. trust in the packages being installed and their maintainers.

## Code execution

Due to the design of the Python packaging ecosystem and the dynamic
nature of Python itself, there are many cases where uv can execute arbitrary code. For example:

- uv invokes Python interpreters on the system to retrieve metadata
- uv builds source distributions as described by PEP 517
- uv may build packages from the requested package indexes

These are not considered vulnerabilities in uv.

## Resource consumption

Per above, there are many cases where uv can execute arbitrary code. As such,
resource consumption (e.g. excess CPU, memory, or disk usage) that's induced
through ordinary packaging flows are not considered vulnerabilities in uv.
