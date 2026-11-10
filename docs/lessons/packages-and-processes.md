# Separate crate modularity from OS process isolation

**Context:** workspace evolution from the 15-crate architecture (#50, #53) to the Synthesized Desktop Companion layout (#191, #194, #198).

**Attempt:** structured the codebase into 18 discrete Cargo crates across six layers (`src/*`) to establish strict compile-time ownership and API facades. Early architectural discussions evaluated whether each major crate or capability (sensing, media store, ambient runtime, engines) should run as an independent daemon communicating over inter-process communication (IPC).

**Outcome:** running every crate as its own operating system process would introduce severe serialization overhead, distributed startup synchronization hazards, and redundant IPC failure modes. Conversely, executing low-level screen capture, accessibility (AX) queries, and media sensing on the desktop UI host thread creates critical risks: macOS and Windows privacy permission prompts can block or abort the process (#178), and heavy tree-walking or pixel analysis can stall the floating panel and menu-bar UI. The architecture converged on isolating the **Probe** sensing subsystem into a dedicated out-of-process daemon communicating over loopback TCP via protobuf and gRPC (#194, #198), while retaining `AmbientRT`, `TweakieCore` (`model-call`, `tweaker`), `MediaManager`, and `Guard` within the companion host process using in-memory actor channels and zero-copy references.

**Lesson:** a Cargo crate boundary is for code ownership, compilation decoupling, and dependency direction; an OS process boundary is for fault containment, platform permission isolation, or independent lifecycle management. Never infer IPC topology from crate count. Use external processes where crash isolation or permission separation is strictly needed, and keep co-dependent runtime orchestration in-process behind clean facades.

**Evidence and limits:** `[packages-and-processes.md](../protocols/packages-and-processes.md)`, ADR-0006, and issues #50, #178, #194, and #198. This boundary decision reflects desktop client constraints (window servers, display capture APIs, and OS permission sandboxes), not cloud microservice architectures.
