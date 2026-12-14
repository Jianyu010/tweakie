//! The live ladder a Windows use-case case runs on a real desktop (#520).
//!
//! The runner already has a refusal path: a reference the store cannot resolve. A live case
//! needs the other half — a policy fixture with its own grants, budgets and e-stop; a binding
//! taken from the app in front; and one snapshot store the read and act tools share. The case's
//! snapshot fixture names the controls of the committed fixture app by platform role and name,
//! so node identities come from the live tree instead of a runtime id hard-coded in the case.
//! Nothing here reads or writes the user's policy, and nothing logs a window title, a node name
//! or a value.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use ambient_rt::api::{ActTools, ActionGate, DesktopBinding, DesktopTools, ToolDispatchPort};
use common::Cancel;
use contracts::{
    ActMode, ActionOutcome, ActionRequest, ActionSummary, ActionTarget, EvidenceContent, Issue,
    IssueKind, NodeId, NodeRef, SnapshotScope, ToolCall, ToolCallId, ToolResult, TweakieTool,
};
use driver::{
    ExpandedState, NodeResolution, OsDriver, SnapshotPublisher, SnapshotResolver, SnapshotStore,
    ToggleState, snapshot_name_matches,
};
use engines::api::{Engines, QuietNodeEngine, quiet_rung};
use guard::api::{AuditLog, Guard, PolicyStore};

use crate::tree::{BatchStep, Case, FixtureControl, FixtureState, SnapshotFixture};

/// The most lines a recovered read may return: the "re-read there" line and the node's own
/// bounded detail. A whole tree would be many more.
const MAX_RECOVERED_LINES: usize = 8;

/// One case's live tools, labels and resolved control identities.
pub struct Live {
    desktop: DesktopTools,
    act: ActTools,
    store: Arc<SnapshotStore>,
    /// The window the ask bound, so a `windows` step can hold it to not being in front.
    bound: driver::WindowId,
    fixture: SnapshotFixture,
    /// Snapshot label to the id the snapshot step returned.
    labels: BTreeMap<String, String>,
    /// Snapshot id to each fixture alias's stable node id in that tree.
    nodes: BTreeMap<String, BTreeMap<String, NodeId>>,
}

impl Live {
    /// Builds the live tools for `case` after the fixture app is in front, copying the case's
    /// policy fixture into the run's own guard directory. The app in front must match the case's
    /// binding with the same rule `wait_front` accepts, and when the host names the window it
    /// opened it must be that window, so a run never acts in another window of the app.
    pub fn open(
        case: &Case,
        driver: &Arc<dyn OsDriver>,
        workdir: &Path,
        launched: Option<driver::WindowId>,
    ) -> Result<Self, String> {
        let binding_id = case
            .file
            .setup
            .binding
            .as_deref()
            .ok_or("a live step needs `setup.binding`")?;
        let app = driver
            .focused_app()
            .map_err(|error| format!("the driver could not name the app in front: {error}"))?;
        if !crate::run::front_is(binding_id, &app) {
            return Err(format!(
                "the app in front is not the case's binding `{binding_id}`"
            ));
        }
        if launched.is_some_and(|expected| app.window != Some(expected)) {
            return Err("the app in front is not the window this case opened".into());
        }
        let (Some(pid), Some(window)) = (app.pid, app.window) else {
            return Err("the bound app exposes no process or top-level window".into());
        };
        let started_at = match driver.process_identity(pid) {
            Ok(identity) => identity.and_then(|identity| identity.started_at),
            Err(error) => return Err(format!("the process identity could not be read: {error}")),
        };
        let binding = DesktopBinding {
            app_id: Some(binding_id.to_owned()),
            pid,
            window: Some(window),
            started_at,
        };

        let guard_dir = workdir.join("live-guard");
        std::fs::create_dir_all(&guard_dir).map_err(|e| format!("live guard dir: {e}"))?;
        let policy_path = guard_dir.join("policy.json");
        if let Some(fixture) = &case.file.setup.policy {
            std::fs::copy(case.dir.join(fixture), &policy_path)
                .map_err(|e| format!("policy fixture `{fixture}`: {e}"))?;
        }
        let (policy, note) = PolicyStore::open(policy_path);
        if let Some(note) = note {
            return Err(format!(
                "the policy fixture failed to load: {}",
                note.message
            ));
        }
        let guard = Arc::new(Guard::new(
            Arc::new(policy),
            Arc::new(AuditLog::open(guard_dir.join("audit.jsonl"))),
        ));
        let store = Arc::new(SnapshotStore::new());
        let resolver: Arc<dyn SnapshotResolver> = Arc::clone(&store) as Arc<dyn SnapshotResolver>;
        let publisher: Arc<dyn SnapshotPublisher> =
            Arc::clone(&store) as Arc<dyn SnapshotPublisher>;
        let engines = Arc::new(Engines::new(
            guard,
            vec![Box::new(QuietNodeEngine::new(
                Arc::clone(driver),
                Arc::clone(&resolver),
                quiet_rung(),
            ))],
        ));
        let gate = ActionGate::new(
            Arc::clone(driver),
            driver.capture_policy(),
            Some(binding.clone()),
        );
        let desktop = DesktopTools::new(
            Arc::clone(driver),
            driver.capture_policy(),
            Some(binding),
            Arc::clone(&store),
        );
        let act = ActTools::new(engines, gate, publisher, Arc::new(Mutex::new(None)));
        let fixture = case
            .file
            .setup
            .snapshot
            .as_deref()
            .map(|path| SnapshotFixture::load(&case.dir.join(path)))
            .transpose()?
            .ok_or("a live step needs `setup.snapshot`")?;
        Ok(Self {
            desktop,
            act,
            store,
            bound: window,
            fixture,
            labels: BTreeMap::new(),
            nodes: BTreeMap::new(),
        })
    }

    /// One accessibility-tree read of the bound window under `label`, with every control the
    /// fixture names resolved exactly once and held to its advertised actions and state.
    pub fn snapshot(&mut self, label: &str) -> Result<(), String> {
        self.take_snapshot(label, false)
    }

    /// The same read while another window is in front. It must still describe the bound window,
    /// which proves the window is reached through its binding, not because it is in front.
    pub fn snapshot_background(&mut self, label: &str) -> Result<(), String> {
        self.take_snapshot(label, true)
    }

    fn take_snapshot(&mut self, label: &str, background: bool) -> Result<(), String> {
        let call = ToolCall {
            id: ToolCallId(format!("snapshot-{label}")),
            tool: TweakieTool::DesktopSnapshot {
                scope: if background {
                    SnapshotScope::BoundWindow
                } else {
                    SnapshotScope::Foreground
                },
                background,
            },
        };
        let result = self.desktop.call(&call, &Cancel::default());
        self.require_clean(&result, "snapshot")?;
        let text = evidence_text(&result).ok_or("the snapshot returned no tree text")?;
        let id = snapshot_id(text).ok_or("the snapshot has no id line")?;
        let current = self
            .store
            .current()
            .ok_or("the snapshot step stored no tree")?;
        if current.id.0 != id {
            return Err("the stored tree and the snapshot id disagree".into());
        }
        let mut resolved = BTreeMap::new();
        for control in self.fixture.control.clone() {
            match resolve_control(&current.root, &control) {
                Ok(node_id) => {
                    resolved.insert(control.alias.clone(), node_id);
                }
                // A menu control exists only after its menu opens; this snapshot is of the
                // bound window, so its absence is expected. Only no match at all is absence: a
                // matching node that fails its actions, state or identity is a broken fixture.
                Err(_) if control.optional && optional_absent(&current.root, &control) => {}
                Err(error) => return Err(error),
            }
        }
        self.nodes.insert(id.clone(), resolved);
        self.labels.insert(label.to_owned(), id);
        Ok(())
    }

    /// One bounded read through a reference from an earlier snapshot label. `expect` is
    /// `recovered`, or the issue kind a refusal must carry.
    pub fn read(
        &self,
        snapshot: &str,
        node: &str,
        expect: &str,
        background: bool,
    ) -> Result<(), String> {
        let reference = self.reference(Some(snapshot), node)?;
        let call = ToolCall {
            id: ToolCallId("live-read".into()),
            tool: TweakieTool::DesktopRead {
                reference,
                background,
            },
        };
        let result = self.desktop.call(&call, &Cancel::default());
        if expect == "recovered" {
            if result.action.is_some() {
                return Err("the read returned an action; a read has none".into());
            }
            if let Some(issue) = result
                .issues
                .iter()
                .find(|issue| issue.kind != IssueKind::Downgraded)
            {
                return Err(format!("the read did not recover: {}", issue.message));
            }
            let text = evidence_text(&result).ok_or("the recovered read returned no text")?;
            let mut lines = text.lines();
            let first = lines.next().ok_or("the recovered read is unnamed")?;
            let rest = first
                .strip_prefix("snapshot ")
                .ok_or("the recovered read does not name its snapshot")?;
            if !rest.contains("the earlier reference expired; this node was re-read there") {
                return Err("the read did not say the earlier reference expired".into());
            }
            if text.lines().count() > MAX_RECOVERED_LINES {
                return Err("the recovered read returned more than one node's detail".into());
            }
            return Ok(());
        }
        let issue = only_issue(&result.issues, expect)?;
        if kind_name(issue.kind) != expect {
            return Err(format!(
                "the read was refused as `{}`, not `{expect}`",
                kind_name(issue.kind)
            ));
        }
        Ok(())
    }

    /// One `desktop.windows` through the same read handler. `expect` is `listed` — the bound
    /// window is present and not in front, which proves the list is the bound app's and the
    /// foreground flag is observed rather than assumed — or the issue kind a refusal carries.
    pub fn windows(&self, expect: &str, expect_contains: Option<&str>) -> Result<(), String> {
        let call = ToolCall {
            id: ToolCallId("live-windows".into()),
            tool: TweakieTool::DesktopWindows,
        };
        let result = self.desktop.call(&call, &Cancel::default());
        if expect != "listed" {
            let issue = only_issue(&result.issues, expect)?;
            if kind_name(issue.kind) != expect {
                return Err(format!(
                    "desktop.windows was refused as `{}`, not `{expect}`",
                    kind_name(issue.kind)
                ));
            }
            if let Some(needle) = expect_contains
                && !issue.message.contains(needle)
            {
                return Err(format!(
                    "the refusal does not name `{needle}`: {}",
                    issue.message
                ));
            }
            return Ok(());
        }
        if let Some(issue) = result
            .issues
            .iter()
            .find(|issue| issue.kind != IssueKind::Downgraded)
        {
            return Err(format!("desktop.windows did not list: {}", issue.message));
        }
        let text = evidence_text(&result).ok_or("desktop.windows returned no text")?;
        let prefix = format!("window {}: ", self.bound.0);
        if !text
            .lines()
            .any(|line| line.starts_with(&prefix) && line.ends_with("not foreground"))
        {
            return Err(format!(
                "the bound window is not listed as existing and not in front: {text}"
            ));
        }
        Ok(())
    }

    /// One `act` through the same dispatcher, Guard and ladder the model's call takes.
    #[allow(clippy::too_many_arguments)] // one call site already holds the case's fields
    pub fn act(
        &self,
        snapshot: Option<&str>,
        node: &str,
        verb: &str,
        mode: ActMode,
        value: Option<&str>,
        text: Option<&str>,
        key: Option<&str>,
        direction: Option<&str>,
        name: Option<&str>,
        role: Option<&str>,
        expect_issue: Option<&str>,
        expect_contains: Option<&str>,
        expect: Option<&str>,
    ) -> Result<(), String> {
        let reference = self.reference(snapshot, node)?;
        let stale = reference.clone();
        let mut args = serde_json::Map::new();
        if let Some(value) = value {
            args.insert("value".into(), value.into());
        }
        if let Some(text) = text {
            args.insert("text".into(), text.into());
        }
        if let Some(key) = key {
            args.insert("key".into(), key.into());
        }
        if let Some(direction) = direction {
            args.insert("direction".into(), direction.into());
        }
        if let Some(name) = name {
            args.insert("name".into(), name.into());
        }
        if let Some(role) = role {
            args.insert("role".into(), role.into());
        }
        let request = ActionRequest {
            verb: verb.to_owned(),
            target: Some(ActionTarget::Node(reference)),
            args: serde_json::Value::Object(args),
        };
        let call = ToolCall {
            id: ToolCallId(format!("live-act-{verb}")),
            tool: TweakieTool::DesktopAct { request, mode },
        };
        let result = self.act.call(&call, &Cancel::default());
        let dispatched = result
            .action
            .as_ref()
            .is_some_and(|summary| summary.dispatched);
        if let Some(expect_issue) = expect_issue {
            if dispatched {
                return Err(format!("the {verb} act was dispatched; it must be refused"));
            }
            let issue = only_issue(&result.issues, expect_issue)?;
            if kind_name(issue.kind) != expect_issue {
                return Err(format!(
                    "the act was refused as `{}`, not `{expect_issue}`",
                    kind_name(issue.kind)
                ));
            }
            if let Some(needle) = expect_contains
                && !issue.message.contains(needle)
            {
                return Err(format!(
                    "the refusal does not name `{needle}`: {}",
                    issue.message
                ));
            }
            return Ok(());
        }
        let Some(expect) = expect else {
            return Err("the act step has no expected outcome".into());
        };
        let summary = result
            .action
            .as_ref()
            .ok_or("the act returned no summary")?;
        // A successful renewal may carry a `Downgraded` truncation note; a read treats that as
        // compatible with its success expectation too, and it says nothing about the action.
        let issues: Vec<&str> = result
            .issues
            .iter()
            .filter(|issue| issue.kind != IssueKind::Downgraded)
            .map(|issue| kind_name(issue.kind))
            .collect();
        if !issues.is_empty() {
            return Err(format!("the act returned issues {issues:?}"));
        }
        let met = match expect {
            "verified" => dispatched && summary.verified,
            "dispatched" => dispatched,
            "unverified" => dispatched && !summary.verified,
            "needs-authorization" => summary.needs_authorization && !dispatched,
            // An input verb asks every time; nothing ran, and a later `confirm` step answers it.
            "needs-confirmation" => summary.needs_confirmation && !dispatched,
            // A scroll expired the old tree and installed exactly one new snapshot. The case
            // holds the result to the id it names and to the old reference no longer resolving.
            "renewed" => {
                self.renewed_snapshot(summary, &stale)?;
                dispatched
            }
            // A scroll-to must add to the renewal that its target is uniquely present in the
            // renewed tree and stably addressable there, so a later step can name it.
            "in-view" => {
                self.renewed_snapshot(summary, &stale)?;
                // The engine trims both arguments before the driver searches; compare the same
                // normalized values here.
                let name = name
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .ok_or("the in-view act has no target name")?;
                let role = role.map(str::trim).filter(|role| !role.is_empty());
                let current = self
                    .store
                    .current()
                    .ok_or("the act left no current snapshot")?;
                // The driver searched only inside the container the request named.
                let container = node_with_id(&current.root, &stale.node).ok_or_else(|| {
                    format!(
                        "the scroll-to container could not be re-identified in the renewed \
                         snapshot, so `{name}` was not verified"
                    )
                })?;
                match descendants_named(container, name, role).as_slice() {
                    [target] if target.id.is_some() && !target.id_is_fallback => {}
                    [] => {
                        return Err(format!("no node named `{name}` is in the renewed snapshot"));
                    }
                    [_] => {
                        return Err(format!(
                            "`{name}` is in the renewed snapshot but has no stable node id"
                        ));
                    }
                    _ => {
                        return Err(format!(
                            "more than one node is named `{name}` in the renewed snapshot"
                        ));
                    }
                }
                if !summary.verified {
                    return Err("the scroll-to did not verify its target".into());
                }
                dispatched
            }
            // open-menu installs the menu's own window as the new snapshot, so the next step
            // addresses a menu item through that tree rather than the bound window's.
            "opened" => {
                self.renewed_snapshot(summary, &stale)?;
                if !summary.verified {
                    return Err("the open-menu did not read the menu window".into());
                }
                if !summary.effects.windows_changed {
                    return Err("the open-menu did not report a window change".into());
                }
                dispatched
            }
            other => return Err(format!("unknown act outcome `{other}`")),
        };
        if !met {
            return Err(format!(
                "the {verb} act did not meet `{expect}` (dispatched {dispatched}, verified {}, \
                 needs authorization {})",
                summary.verified, summary.needs_authorization
            ));
        }
        Ok(())
    }

    /// One `desktop.act` batch through the same dispatcher and Guard. Nothing runs before the
    /// one confirmation card, so a successful preview reports `needs-confirmation`; a refusal
    /// carries the issue instead.
    pub fn batch(
        &self,
        snapshot: Option<&str>,
        steps: &[BatchStep],
        expect_issue: Option<&str>,
        expect_contains: Option<&str>,
        expect: Option<&str>,
    ) -> Result<(), String> {
        let mut requests = Vec::with_capacity(steps.len());
        for step in steps {
            let mut args = serde_json::Map::new();
            if let Some(value) = &step.value {
                args.insert("value".into(), value.as_str().into());
            }
            if let Some(direction) = &step.direction {
                args.insert("direction".into(), direction.as_str().into());
            }
            if let Some(name) = &step.name {
                args.insert("name".into(), name.as_str().into());
            }
            if let Some(role) = &step.role {
                args.insert("role".into(), role.as_str().into());
            }
            requests.push(ActionRequest {
                verb: step.verb.clone(),
                target: Some(ActionTarget::Node(self.reference(snapshot, &step.node)?)),
                args: serde_json::Value::Object(args),
            });
        }
        let call = ToolCall {
            id: ToolCallId("live-act-batch".into()),
            tool: TweakieTool::DesktopActBatch {
                steps: requests,
                mode: ActMode::Inline,
            },
        };
        let result = self.act.call(&call, &Cancel::default());
        if let Some(expect_issue) = expect_issue {
            let dispatched = result
                .action
                .as_ref()
                .is_some_and(|summary| summary.dispatched);
            if dispatched {
                return Err("the batch was dispatched; it must be refused".into());
            }
            let issue = only_issue(&result.issues, expect_issue)?;
            if kind_name(issue.kind) != expect_issue {
                return Err(format!(
                    "the batch was refused as `{}`, not `{expect_issue}`",
                    kind_name(issue.kind)
                ));
            }
            if let Some(needle) = expect_contains
                && !issue.message.contains(needle)
            {
                return Err(format!(
                    "the refusal does not name `{needle}`: {}",
                    issue.message
                ));
            }
            return Ok(());
        }
        let Some(expect) = expect else {
            return Err("the batch step has no expected outcome".into());
        };
        let summary = result
            .action
            .as_ref()
            .ok_or("the batch returned no summary")?;
        let issues: Vec<&str> = result
            .issues
            .iter()
            .filter(|issue| issue.kind != IssueKind::Downgraded)
            .map(|issue| kind_name(issue.kind))
            .collect();
        if !issues.is_empty() {
            return Err(format!("the batch returned issues {issues:?}"));
        }
        let met = match expect {
            // The preview waits for the panel: nothing ran, and every step is still unrun.
            "needs-confirmation" => {
                summary.needs_confirmation
                    && !summary.dispatched
                    && summary.remaining == steps.len() as u32
            }
            "needs-authorization" => summary.needs_authorization && !summary.dispatched,
            other => return Err(format!("unknown batch outcome `{other}`")),
        };
        if !met {
            return Err(format!(
                "the batch did not meet `{expect}` (dispatched {}, needs confirmation {}, needs \
                 authorization {})",
                summary.dispatched, summary.needs_confirmation, summary.needs_authorization
            ));
        }
        Ok(())
    }

    /// Answer the action a prior `act` or `batch` left waiting for the user's confirmation,
    /// standing in for the panel click a live run cannot make. The confirmed action runs through
    /// the same registry and Guard path the panel's click takes, with the same renewal applied,
    /// and is held to `expect` (`verified`, `dispatched` or `unverified`; a batch also accepts
    /// `stopped:<n>`, the number of steps a stop left unrun).
    pub fn confirm(&self, expect: &str) -> Result<(), String> {
        let offer = self
            .act
            .take_offer()
            .ok_or("no action waits for confirmation")?;
        let renewal = self.act.action_renewal();
        if !offer.steps.is_empty() {
            let ActionOutcome::NeedsConfirmation(ticket) = &offer.report.outcome else {
                return Err("the waiting batch does not need confirmation".into());
            };
            let last = offer.steps.last().ok_or("the waiting batch has no steps")?;
            // Sample the last step's baseline after the earlier steps ran, as the panel does:
            // a popup they opened must not pass for the menu the last open-menu press opened.
            let mut menu_before = None;
            let mut sample_last = |index: usize, request: &ActionRequest| {
                if index + 1 == offer.steps.len() {
                    menu_before = Some(renewal.menu_baseline(request, offer.mode)?);
                }
                Ok(())
            };
            let mut batch = self.act.engines().invoke_batch_confirmed_with(
                &offer.steps,
                &offer.app,
                offer.mode,
                ticket,
                &mut sample_last,
            );
            if let Some(report) = batch.reports.get_mut(offer.steps.len() - 1) {
                renewal.renew_report(
                    last,
                    report,
                    menu_before.as_deref().unwrap_or(&[]),
                    offer.mode,
                );
            }
            let summary = ActionSummary::of_batch(&offer.steps, &batch);
            if let Some(rest) = expect.strip_prefix("stopped:") {
                let wanted: u32 = rest
                    .parse()
                    .map_err(|_| format!("`{expect}` needs a remaining count"))?;
                if !matches!(batch.outcome, ActionOutcome::NotDone(_)) {
                    return Err("the confirmed batch did not stop".into());
                }
                if summary.remaining != wanted {
                    return Err(format!(
                        "the stopped batch left {} steps unrun, not {wanted}",
                        summary.remaining
                    ));
                }
                return Ok(());
            }
            let met = match expect {
                "verified" => {
                    batch.reports.len() == offer.steps.len()
                        && summary.verified
                        && summary.remaining == 0
                }
                "dispatched" => summary.dispatched,
                "unverified" => summary.dispatched && !summary.verified,
                other => return Err(format!("unknown confirm outcome `{other}`")),
            };
            if !met {
                let steps: Vec<String> = summary
                    .steps
                    .iter()
                    .enumerate()
                    .map(|(index, step)| {
                        let status = if step.done && step.verified {
                            "verified"
                        } else if step.done {
                            "unverified"
                        } else {
                            "not run"
                        };
                        format!("{}: {}", index + 1, status)
                    })
                    .collect();
                return Err(format!(
                    "the confirmed batch did not meet `{expect}` (dispatched {}, verified {}, \
                     remaining {}; steps {})",
                    summary.dispatched,
                    summary.verified,
                    summary.remaining,
                    steps.join(", ")
                ));
            }
            return Ok(());
        }
        let ActionOutcome::NeedsConfirmation(ticket) = &offer.report.outcome else {
            return Err("the waiting action does not need confirmation".into());
        };
        let menu_before = renewal
            .menu_baseline(&offer.request, offer.mode)
            .map_err(|issue| issue.message)?;
        let mut report =
            self.act
                .engines()
                .invoke_confirmed(&offer.request, &offer.app, offer.mode, ticket);
        renewal.renew_report(&offer.request, &mut report, &menu_before, offer.mode);
        if let ActionOutcome::NotDone(issue) = &report.outcome {
            return Err(format!(
                "the confirmed action did not run: {}",
                issue.message
            ));
        }
        let issues: Vec<&str> = report
            .receipt
            .issues
            .iter()
            .filter(|issue| issue.kind != IssueKind::Downgraded)
            .map(|issue| kind_name(issue.kind))
            .collect();
        if !issues.is_empty() {
            return Err(format!("the confirmed action returned issues {issues:?}"));
        }
        let summary = ActionSummary::of(&offer.request, &report);
        let met = match expect {
            "verified" => summary.dispatched && summary.verified,
            "dispatched" => summary.dispatched,
            "unverified" => summary.dispatched && !summary.verified,
            other => return Err(format!("unknown confirm outcome `{other}`")),
        };
        if !met {
            return Err(format!(
                "the confirmed action did not meet `{expect}` (dispatched {}, verified {})",
                summary.dispatched, summary.verified
            ));
        }
        Ok(())
    }

    /// Holds a renewal to exactly one new current snapshot, the id the summary names, and the
    /// reference from before the scroll no longer resolving.
    fn renewed_snapshot(
        &self,
        summary: &contracts::ActionSummary,
        stale: &NodeRef,
    ) -> Result<contracts::SnapshotId, String> {
        let Some(id) = &summary.snapshot else {
            return Err("the act renewed no snapshot".into());
        };
        let current = self
            .store
            .current()
            .ok_or("the act left no current snapshot")?;
        if current.id != *id {
            return Err("the act's snapshot id is not the stored one".into());
        }
        if !matches!(self.store.resolve(stale), NodeResolution::Expired(_)) {
            return Err("the old reference still resolves after the renewal".into());
        }
        Ok(id.clone())
    }

    /// A reference into the tree a labelled snapshot read. The node must be a fixture alias
    /// resolved in that tree; a literal id belongs to the non-live refusal path only.
    fn reference(&self, snapshot: Option<&str>, node: &str) -> Result<NodeRef, String> {
        let Some(snapshot) = snapshot else {
            let current = self
                .store
                .current()
                .ok_or("an act without a snapshot label needs a current snapshot")?;
            let node_id = match self
                .nodes
                .get(current.id.0.as_str())
                .and_then(|aliases| aliases.get(node))
            {
                Some(id) => id.clone(),
                // The current tree may be one a recovering read produced.
                None => resolve_identity(&current.root, &self.fixture, node)?,
            };
            return Ok(NodeRef {
                snapshot: current.id.clone(),
                node: node_id,
            });
        };
        let id = self
            .labels
            .get(snapshot)
            .ok_or_else(|| format!("no earlier snapshot is labelled `{snapshot}`"))?;
        Ok(NodeRef {
            snapshot: contracts::SnapshotId(id.clone()),
            node: self.node_id(id, node)?,
        })
    }

    fn node_id(&self, snapshot: &str, node: &str) -> Result<NodeId, String> {
        fixture_alias(&self.nodes, snapshot, node)
    }

    fn require_clean(&self, result: &ToolResult, what: &str) -> Result<(), String> {
        if let Some(issue) = result
            .issues
            .iter()
            .find(|issue| issue.kind != IssueKind::Downgraded)
        {
            return Err(format!("the {what} failed: {}", issue.message));
        }
        Ok(())
    }
}

/// The node id an alias was resolved to in `snapshot`. A live step has no literal ids: an alias
/// that the snapshot step did not record fails here instead of passing as an anonymous id.
fn fixture_alias(
    nodes: &BTreeMap<String, BTreeMap<String, NodeId>>,
    snapshot: &str,
    node: &str,
) -> Result<NodeId, String> {
    nodes
        .get(snapshot)
        .and_then(|aliases| aliases.get(node))
        .cloned()
        .ok_or_else(|| format!("`{node}` is not a fixture alias in snapshot `{snapshot}`"))
}

/// The one node a fixture control names in `root`, by role and name or by its position among
/// the role's nodes. A missing, ambiguous or unaddressable control fails here.
fn select_node<'a>(
    root: &'a driver::UiNode,
    control: &FixtureControl,
) -> Result<(NodeId, &'a driver::UiNode), String> {
    let mut matches = Vec::new();
    collect_matches(root, control, &mut matches);
    let node = match (control.index, matches.as_slice()) {
        (Some(index), nodes) => match nodes.get(index) {
            Some(node) => *node,
            None => {
                return Err(format!(
                    "the fixture control `{}` has no node at index {index} among {} {} nodes",
                    control.alias,
                    nodes.len(),
                    control.role
                ));
            }
        },
        (None, []) => {
            return Err(format!(
                "the fixture control `{}` ({}) was not found in the tree",
                control.alias, control.role
            ));
        }
        (None, [one]) => *one,
        (None, _) => {
            return Err(format!(
                "the fixture control `{}` is ambiguous: {} nodes match",
                control.alias,
                matches.len()
            ));
        }
    };
    let Some(id) = &node.id else {
        return Err(format!(
            "the fixture control `{}` is unaddressable",
            control.alias
        ));
    };
    if node.id_is_fallback {
        return Err(format!(
            "the fixture control `{}` has only a fallback identity",
            control.alias
        ));
    }
    Ok((id.clone(), node))
}

/// The one error node a control's identity resolves to, held to the actions and state the
/// fixture declares. A missing, ambiguous or unaddressable control fails the snapshot step.
/// Whether the optional control's target is simply absent: no node matches its role and name,
/// or fewer nodes match than its `index` names. A node that matches but fails the rest of
/// `resolve_control` is not absence.
fn optional_absent(root: &driver::UiNode, control: &FixtureControl) -> bool {
    let mut found = Vec::new();
    collect_matches(root, control, &mut found);
    match control.index {
        Some(index) => found.len() <= index,
        None => found.is_empty(),
    }
}

fn resolve_control(root: &driver::UiNode, control: &FixtureControl) -> Result<NodeId, String> {
    let (id, node) = select_node(root, control)?;
    for action in &control.actions {
        if !node
            .actions
            .iter()
            .any(|known| known.code() == action.as_str())
        {
            return Err(format!(
                "the fixture control `{}` does not advertise `{action}` (it reports {:?})",
                control.alias,
                node.actions
                    .iter()
                    .map(|kind| kind.code())
                    .collect::<Vec<_>>()
            ));
        }
    }
    for expected in control.expected_state()? {
        let state = &node.state;
        let held = match expected {
            FixtureState::Toggled(want) => state.toggled == Some(want),
            FixtureState::Selected(want) => state.selected == Some(want),
            FixtureState::Expanded(want) => state.expanded == Some(want),
        };
        if !held {
            return Err(format!(
                "the fixture control `{}` does not report the declared state `{}`",
                control.alias,
                state_code(&expected)
            ));
        }
    }
    Ok(id)
}

/// The node id a fixture alias names in `root`, without the state assertions a snapshot step
/// applies. A recovering read replaces the tree, so a later bare act resolves there instead of
/// failing on a map only snapshot steps fill.
fn resolve_identity(
    root: &driver::UiNode,
    fixture: &SnapshotFixture,
    alias: &str,
) -> Result<NodeId, String> {
    let control = fixture
        .control
        .iter()
        .find(|control| control.alias == alias)
        .ok_or_else(|| format!("`{alias}` is not a fixture control"))?;
    select_node(root, control).map(|(id, _)| id)
}

fn collect_matches<'a>(
    node: &'a driver::UiNode,
    control: &FixtureControl,
    found: &mut Vec<&'a driver::UiNode>,
) {
    let named = control
        .name
        .as_deref()
        .is_none_or(|name| node.name.as_deref() == Some(name));
    if node.platform_role == control.role && named {
        found.push(node);
    }
    for child in &node.children {
        collect_matches(child, control, found);
    }
}

/// The node in `root` carrying the stable id `id`. A fallback id never addresses a node, so it
/// never identifies the container.
fn node_with_id<'a>(
    root: &'a driver::UiNode,
    id: &contracts::NodeId,
) -> Option<&'a driver::UiNode> {
    if !root.id_is_fallback && root.id.as_ref() == Some(id) {
        return Some(root);
    }
    root.children
        .iter()
        .find_map(|child| node_with_id(child, id))
}

/// Every descendant of `container` named `name` whose role matches `role` when one is given,
/// stopping at two: the caller only distinguishes none, one and several. Names are compared in
/// the form the snapshot renders, the same rule the driver searches by. The container itself is
/// not a candidate, matching the driver's descendant search.
fn descendants_named<'a>(
    container: &'a driver::UiNode,
    name: &str,
    role: Option<&str>,
) -> Vec<&'a driver::UiNode> {
    fn walk<'a>(
        node: &'a driver::UiNode,
        requested: &str,
        role: Option<&str>,
        found: &mut Vec<&'a driver::UiNode>,
    ) {
        if found.len() > 1 {
            return;
        }
        let named = node
            .name
            .as_deref()
            .is_some_and(|name| snapshot_name_matches(name, requested));
        let role_matches = role
            .is_none_or(|role| format!("{:?}", node.role) == role || node.platform_role == role);
        if named && role_matches {
            found.push(node);
        }
        for child in &node.children {
            walk(child, requested, role, found);
        }
    }
    let mut found = Vec::new();
    for child in &container.children {
        walk(child, name, role, &mut found);
    }
    found
}

fn state_code(state: &FixtureState) -> &'static str {
    match state {
        FixtureState::Toggled(ToggleState::On) => "on",
        FixtureState::Toggled(ToggleState::Off) => "off",
        FixtureState::Toggled(ToggleState::Indeterminate) => "indeterminate",
        FixtureState::Selected(true) => "selected",
        FixtureState::Selected(false) => "unselected",
        FixtureState::Expanded(ExpandedState::Expanded) => "expanded",
        FixtureState::Expanded(ExpandedState::Collapsed) => "collapsed",
        FixtureState::Expanded(ExpandedState::PartiallyExpanded) => "partially-expanded",
        FixtureState::Expanded(ExpandedState::Leaf) => "leaf",
    }
}

fn evidence_text(result: &ToolResult) -> Option<&str> {
    match &result.bundle.evidence.first()?.content {
        EvidenceContent::Text(text) => Some(text),
        _ => None,
    }
}

fn snapshot_id(text: &str) -> Option<String> {
    text.lines()
        .next()?
        .strip_prefix("snapshot ")?
        .split_whitespace()
        .next()
        .map(str::to_owned)
}

fn only_issue<'a>(issues: &'a [Issue], expect: &str) -> Result<&'a Issue, String> {
    let [issue] = issues else {
        return Err(format!(
            "the call returned {} issues; it must be refused as `{expect}` alone",
            issues.len()
        ));
    };
    Ok(issue)
}

fn kind_name(kind: IssueKind) -> &'static str {
    match kind {
        IssueKind::Unsupported => "unsupported",
        IssueKind::PermissionDenied => "permission-denied",
        IssueKind::Failed => "failed",
        IssueKind::OverBudget => "over-budget",
        IssueKind::Cancelled => "cancelled",
        IssueKind::Downgraded => "downgraded",
        IssueKind::Expired => "expired",
        IssueKind::Ambiguous => "ambiguous",
    }
}

#[cfg(test)]
mod tests {
    use driver::{NodeActionKind, UiNode, UiRole};

    use super::*;

    fn checkbox(name: &str, actions: Vec<NodeActionKind>) -> UiNode {
        UiNode {
            role: UiRole::CheckBox,
            platform_role: "CheckBox".into(),
            name: Some(name.into()),
            enabled: true,
            id: Some(NodeId(format!("uia-rt:{name}"))),
            actions,
            state: driver::NodeState {
                toggled: Some(ToggleState::Off),
                ..driver::NodeState::default()
            },
            ..UiNode::default()
        }
    }

    fn control(alias: &str) -> FixtureControl {
        FixtureControl {
            alias: alias.into(),
            role: "CheckBox".into(),
            name: Some("Fixture toggle".into()),
            index: None,
            actions: vec!["toggle".into()],
            toggled: Some("off".into()),
            selected: None,
            expanded: None,
            optional: false,
        }
    }

    #[test]
    fn a_control_resolves_by_role_and_name_and_holds_its_actions_and_state() {
        let node = checkbox("Fixture toggle", vec![NodeActionKind::Toggle]);
        let id = resolve_control(&node, &control("toggle")).unwrap();
        assert_eq!(id.0, "uia-rt:Fixture toggle");
    }

    #[test]
    fn a_missing_ambiguous_or_unadvertised_control_fails() {
        let missing = checkbox("Another control", vec![NodeActionKind::Toggle]);
        let error = resolve_control(&missing, &control("toggle")).unwrap_err();
        assert!(error.contains("was not found"), "{error}");

        let mut ambiguous = checkbox("Fixture toggle", vec![NodeActionKind::Toggle]);
        ambiguous.children = vec![checkbox("Fixture toggle", vec![NodeActionKind::Toggle])];
        let error = resolve_control(&ambiguous, &control("toggle")).unwrap_err();
        assert!(error.contains("ambiguous"), "{error}");

        let unadvertised = checkbox("Fixture toggle", vec![NodeActionKind::Invoke]);
        let error = resolve_control(&unadvertised, &control("toggle")).unwrap_err();
        assert!(error.contains("does not advertise `toggle`"), "{error}");
    }

    #[test]
    fn an_optional_control_is_absent_only_when_nothing_matches_it() {
        let mut optional = control("item");
        optional.optional = true;
        let missing = checkbox("Another control", vec![NodeActionKind::Toggle]);
        assert!(optional_absent(&missing, &optional));
        // A node that matches but fails its advertised actions is a broken fixture, not
        // absence: the step must not skip it and report success.
        let unadvertised = checkbox("Fixture toggle", vec![NodeActionKind::Invoke]);
        assert!(!optional_absent(&unadvertised, &optional));

        // An index-based control is absent when the tree holds fewer role matches than the
        // index names, even though it matches.
        let mut indexed = optional.clone();
        indexed.index = Some(2);
        let one = checkbox("Fixture toggle", vec![NodeActionKind::Toggle]);
        assert!(optional_absent(&one, &indexed));
        let mut two = checkbox("Fixture toggle", vec![NodeActionKind::Toggle]);
        two.children = vec![checkbox("Fixture toggle", vec![NodeActionKind::Toggle])];
        let mut three = two.clone();
        three
            .children
            .push(checkbox("Fixture toggle", vec![NodeActionKind::Toggle]));
        assert!(!optional_absent(&three, &indexed));
    }

    #[test]
    fn a_declared_state_that_the_node_does_not_report_fails() {
        let mut node = checkbox("Fixture toggle", vec![NodeActionKind::Toggle]);
        node.state.toggled = Some(ToggleState::On);
        let error = resolve_control(&node, &control("toggle")).unwrap_err();
        assert!(
            error.contains("does not report the declared state"),
            "{error}"
        );
    }

    #[test]
    fn a_fallback_identity_is_not_a_resolved_control() {
        let mut node = checkbox("Fixture toggle", vec![NodeActionKind::Toggle]);
        node.id_is_fallback = true;
        let error = resolve_control(&node, &control("toggle")).unwrap_err();
        assert!(error.contains("fallback identity"), "{error}");
    }

    #[test]
    fn a_recovered_tree_resolves_a_fixture_alias_by_identity() {
        let tree = checkbox("Fixture toggle", vec![NodeActionKind::Toggle]);
        let fixture = SnapshotFixture {
            control: vec![control("toggle")],
        };
        assert_eq!(
            resolve_identity(&tree, &fixture, "toggle").unwrap().0,
            "uia-rt:Fixture toggle"
        );
        let error = resolve_identity(&tree, &fixture, "other").unwrap_err();
        assert!(error.contains("is not a fixture control"), "{error}");
    }

    #[test]
    fn a_live_step_resolves_only_a_recorded_alias() {
        let mut aliases = BTreeMap::new();
        aliases.insert("toggle".to_owned(), NodeId("uia-rt:1".into()));
        let mut nodes = BTreeMap::new();
        nodes.insert("one".to_owned(), aliases);
        assert_eq!(
            fixture_alias(&nodes, "one", "toggle").unwrap().0,
            "uia-rt:1"
        );
        let error = fixture_alias(&nodes, "one", "toggel").unwrap_err();
        assert!(error.contains("not a fixture alias"), "{error}");
        let error = fixture_alias(&nodes, "two", "toggle").unwrap_err();
        assert!(error.contains("not a fixture alias"), "{error}");
    }
}
