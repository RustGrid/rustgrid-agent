# Repository quality-gate policy cross-repository fixture

`rustgrid203-backend-policies.json` was emitted by `configured_execution_policy` in the disposable RUSTGRID-203 backend candidate, after the console's synthetic GitHub repository was approved through the real backend and a concurrent synthetic owner approved version 2. It contains only the generated approved and legacy execution policies and their digests. The approved gate is deliberately the harmless command `true`.

Provisional backend base: `e87637908add7029b01a093d0750aec6ab60be7e`; staged tree: `0c226586628a3eeac32449ac4a4e13d852c91a28`. Fixture SHA-256: `660f7ecea471d98f419c88aefc9bcf7b807335c2559a7173a565336498d7cae8`. Reconcile and regenerate from the published backend candidate before shipping.

The worker test wraps the *unchanged* generated policy and digest in a synthetic execution manifest, validates the digest, uses an isolated disposable local checkout, executes only `true`, and captures the actual worker report and lifecycle steps on a loopback test endpoint. The fixture does **not** represent a complete backend-issued HTTP manifest; the loopback result does not prove backend result persistence or signed evidence export. No credentials, real ticket, hosted VM or model requests are involved.
