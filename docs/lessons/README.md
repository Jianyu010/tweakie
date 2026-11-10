# Lessons

[Documentation updates](../UPDATES.md) · [Pending entries](../updates/README.md)

These lessons preserve empirical evidence, prior attempts, and pitfalls discovered during Tweakie's development to prevent repeating past mistakes. They capture hard-won operational and design knowledge across static boundary enforcement, process isolation, privacy guarantees, CI gating on self-hosted runners, and scaffold cohesion. Lessons inform design and verification but do not silently override [protocols](../protocols/README.md).

| Document / area | When to read |
|---|---|
| [A green layer check proves only the encoded static boundaries](import-checks-and-boundaries.md) | Designing static boundary checks or evaluating runtime isolation and prompt-fence claims. |
| [Separate crate modularity from OS process isolation](packages-and-processes.md) | Deciding between Cargo crate boundaries and separate OS processes or IPC daemons. |
| [Privacy enforcement requires default-deny identity and atomic revocation across in-flight state](privacy-and-policy-revocation.md) | Implementing or modifying capture filters, privacy settings, session revocation, or prompt rendering. |
| [Isolate untrusted PR code from write tokens and design around runner/schedule faults](ci-gate-and-self-hosted-runners.md) | Maintaining merge gate workflows, runner security tiers, git transport retries, or platform verification. |
| [Facades and scaffolds map boundaries; cohesive modules and honest issues build them](directory-depth-and-cohesion.md) | Laying out crate architectures, stubbing subsystems, sizing modules, or handling unbuilt operations. |
