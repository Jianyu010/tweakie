# Facades and scaffolds map boundaries; cohesive modules and honest issues build them

**Context:** establishment of the 6-layer Rust workspace (`src/*`) and pre-creating facade crates (`guard`, `engines`, `tweaker`, `ambient-rt`) ahead of full operational implementation (#50, #53, #191, #198).

**Attempt:** laid out 18 crate boundaries and skeleton directory structures early, declaring `pub mod api;` facades and contract types across all layers so that dependencies could be validated by `scripts/ci_layers.py` before internal runtime mechanics were authored.

**Outcome:** establishing crate boundaries and formal facades early was instrumental in locking down the directed acyclic graph (DAG) and enabling multiple developers and automated agents to work in parallel worktrees (#193–#196, #205–#210) without merge conflicts or architectural drift. However, upfront scaffolding introduced distinct risks:
1. Empty submodules and placeholder structs can easily create a deceptive impression of architectural completeness, obscuring what is genuinely wired end-to-end versus what is merely an unbacked facade.
2. Fragmenting code into excessive directory depth—such as creating one folder and file per noun or service type—inflates navigation overhead without improving encapsulation.

**Lesson:**
1. **Contract and facade scaffolds as boundary maps:** leverage crate facades (`pub mod api;`) and declarative schemas to decouple architectural definition from implementation scheduling and unlock parallel streams of work.
2. **Honest issue reporting on unbuilt paths:** every unbuilt or stubbed facade method must explicitly return a typed `contracts::Issue::unsupported("<crate>.<method>")` (or `ActionOutcome::NotDone`) rather than returning mocked dummy data or silently succeeding. Maintain accurate system state in `ARCHITECTURE.md` and `docs/current-status.md` clearly demarcating facade stubs from wired subsystems.
3. **Cohesive module sizing:** prioritize cohesive, multi-responsibility modules (~300 lines as a review signal) over deep trees of single-noun files. Split modules only when justified by separate lifecycle needs, distinct failure domains, or concrete testing boundaries.

**Evidence and limits:** `[code-quality.md](../protocols/code-quality.md)`, `[internal-boundaries.md](../protocols/internal-boundaries.md)`, and issues #50, #53, #191, and #198. Facades and scaffolds organize codebase architecture effectively, but only comprehensive integration tests and accurate status documentation reveal true completion.
