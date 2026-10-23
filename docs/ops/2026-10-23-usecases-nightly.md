# The nightly use-case run on a Mac

Issue #114; design in `docs/specs/2026-10-23-use-cases.md` §11. No CI runner has macOS, so the
nightly tier runs on a Mac from a `launchd` job. Nothing here is installed by the repo: a
maintainer sets it up once on the Mac that will run it.

## What the Mac needs

- **A dedicated clone**, separate from any working checkout. The script switches it to
  `origin/main` every night: `git clone git@github.com:Jianyu010/tweakie.git ~/tweakie-nightly`.
- **An unlocked, idle session at run time.** The Recorder pauses on a locked screen (ADR-0003), so
  a locked Mac records nothing and the recent-activity cases fail. Use a Mac or user account no one
  works on at that hour, set to never lock (and `caffeinate`, below, keeps it awake). A person
  using the Mac during the run changes the frontmost app and the timeline.
- **Permissions, granted once** to the binary that launches the run (the Terminal app, or
  `/bin/bash` when `launchd` starts it): Screen Recording and Accessibility, in System Settings →
  Privacy & Security. The first run also shows two kinds of macOS prompt; allow them:
  - the continuous screen-access prompt;
  - **Automation**, "… wants access to control Preview" (and TextEdit), which lets the runner
    close the documents it opened. Unanswered or denied, the run still completes: each document it
    can't close is left open and noted in `run.json` (`attempts[].notes`) after 5 s.
- **An agent**: the Claude Code CLI logged in (the default), or `--agent anthropic-api` with the
  key in the Keychain under the account Tweakie's Settings use.
- **Preview, TextEdit and Finder**: the cases open fixtures in them. The runner closes only the
  documents it opened.

## Run it by hand first

```bash
TWEAKIE_REPO=~/tweakie-nightly ~/tweakie-nightly/scripts/usecases-nightly.sh
```

Results land in `~/Library/Logs/tweakie-usecases/<UTC time>/`: `run.json` (spec §6.3) and
`log.txt`. Exit status: 0 when no case failed, 1 when a case failed, 2 on a setup error.

To check the harness without spending model calls:

```bash
cargo run -p tweakie-usecase -- run --tier nightly --no-agent
```

## Install the job

Save this as `~/Library/LaunchAgents/app.tweakie.usecases-nightly.plist`, with your home directory
in place of `/Users/YOU`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>app.tweakie.usecases-nightly</string>
  <key>ProgramArguments</key>
  <array>
    <string>/usr/bin/caffeinate</string><string>-di</string>
    <string>/bin/bash</string><string>-lc</string>
    <string>/Users/YOU/tweakie-nightly/scripts/usecases-nightly.sh</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>TWEAKIE_REPO</key><string>/Users/YOU/tweakie-nightly</string>
  </dict>
  <key>StartCalendarInterval</key>
  <dict><key>Hour</key><integer>3</integer><key>Minute</key><integer>0</integer></dict>
  <key>StandardOutPath</key><string>/Users/YOU/Library/Logs/tweakie-usecases/launchd.log</string>
  <key>StandardErrorPath</key><string>/Users/YOU/Library/Logs/tweakie-usecases/launchd.log</string>
</dict>
</plist>
```

Then load it, and start one run now to see that it works:

```bash
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/app.tweakie.usecases-nightly.plist
```

```bash
launchctl kickstart -k gui/$(id -u)/app.tweakie.usecases-nightly
```

`bash -l` loads your login shell's `PATH`, so `cargo`, `git` and `claude` resolve as they do in
Terminal. To remove the job: `launchctl bootout gui/$(id -u)/app.tweakie.usecases-nightly`.

## Reading a result

- **`run.json` `verdict`** counts only `active` cases. While every case is still `probation`, it
  reads `BLOCKED` (spec §6.3, §12); look at each case's `verdict` instead.
- **A case's `attempts[].reason`** names the first failing check (`expect.front_app failed`, the
  judge's score and reason, or an agent error).
- **`BLOCKED (judge)`** means a case has a judge but no judge agent was available.

Not built yet (spec §14): baselines and the 20% regression warning, posting a summary to GitHub,
and the weekly and biweekly schedules.
