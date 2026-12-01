# Release evidence

`edition evidence reconcile selection.json` compares an Edition ledger event with independent observations about one repository revision, one platform build and one destination. It reads the local Git objects and the configured cached Edition ledger. The result is a JSON report, suitable for attaching to a Typeset record or returning through Galley. It makes no release or project decisions.

## Inputs

An operator or project authority maintains a selection independently from the candidate and its builder. Pin each file by the SHA-256 of its exact bytes. Authenticate the origin of each observation through the project's established signer or operator policy before selecting its digest. The command verifies pinned bytes and their relationships. An author ID in a downloaded document alone supplies no authentication.

The following selection template shows an app build with Galley acceptance. Replace the example values and digest placeholders. All referenced files are local regular files below the selection's directory. A missing optional block keeps the relevant stage open. A selected file with inconsistent fields or a mismatched digest is refused.

```json
{
  "format": "edition.release-selection/v1",
  "subject": {
    "repository": "https://github.com/example/library",
    "work_item": "message-recheck-library",
    "work_revision": "4",
    "commit": "<full commit>",
    "tree": "<full Git tree object ID>",
    "platform": "android",
    "version": "1.2.0",
    "build": "147",
    "artifact_sha256": "<digest of the release artifact>",
    "channel": "staging",
    "destination": "<exact Edition channel target>"
  },
  "builder": "library-builder",
  "observer": "store-reader",
  "max_age_seconds": 86400,
  "ledger_entry": "<entry ID>",
  "ledger_sha256": "<canonical Edition entry digest>",
  "observation": { "file": "observed.json", "sha256": "<file digest>" },
  "project": {
    "bundle": { "file": "project.json", "sha256": "<file digest>" },
    "claim": "library.release",
    "check": "library.release.recheck",
    "request": "message-recheck-library",
    "decision": "decision-message-recheck-library",
    "checker": "independent-runner",
    "decider": "release-owner"
  }
}
```

**Ledger.** `edition evidence ledger staging` reports cached deployment entries and their canonical digests. Select the latest release attempt at this channel. Reconciliation checks the hash chain, exact entry, configured repository and destination, local Git tree, version and build. An older format lacking a platform, tree, version or build yields partial evidence. The report identifies the local ledger tip, which may lag a remote. Outward Edition plans already synchronize their required source channels.

**Destination.** A second participant retrieves the artifact and provider identity from the destination using its supported read interface. Save a JSON metadata file with `subject`, `provider_reference` (an immutable provider record or capture reference), `ledger_entry` and `observed_at` in UTC. Use the time the destination yielded the bytes.

```sh
edition --by store-reader evidence observe provider-metadata.json received-artifact > observed.json
```

The observation preserves the expected artifact and independently hashes the supplied bytes. A difference survives in the report. The capture must follow the selected ledger event and fall inside the configured age window. For an existing live release with no recorded deployment or project decision, omit `ledger_entry`, `ledger_sha256` and `project` from the selection and set the observation's ledger entry to null. A matching capture yields `historical-observation`. It cannot satisfy a promotion gate.

**Project acceptance.** Provide a trusted `typeset-project/v1` export with the Concordance claim, check and assessment, plus the Galley request and decision. The stable work item is the Galley request ID, and the work revision is its exported entity version in decimal. An accepted return has matching request/claim/check, revision, contribution and authorized actor references. Outstanding independent failures remain visible. An accepted project decision and an independent observation of the destination answer different questions.

**Register.** For a measured release, add a `register` block. Its `gate`, `baseline`, `candidate`, `manifest` and `run_receipt` are separately pinned files of the same shape as `observation` above. Set `baseline_id` and `candidate_id` to the distinct canonical record IDs produced by Register, `lane` to the measurement lane, `runner` to its independently established principal and `executable_revision` to the Register tool's full commit. A file digest and the canonical record ID have different inputs.

The trusted runner supplies the actual `register gate` JSON output and a small receipt alongside the baseline, candidate and source manifest. The receipt fields are `format: "edition.register-run/v1"`, `runner`, `executable_revision`, `command: "register gate"`, `manifest_file_sha256`, `gate_file_sha256` and the complete `subject`. Only an observer able to link the measured artifact to the release artifact can attest the subject. Edition checks the expected report against the lane, manifest metric set, baseline, candidate, commit, version, build and artifact receipt. Regression fails the intake. Noise or incomplete coverage yields partial evidence. The runner remains responsible for executing Register and validating its measurements.

## Optional promotion gate

In the destination channel's configuration, add a source evidence policy only when that product has suitable independently selected evidence. The source must be a different recorded channel already listed in the destination's `requires`. A source platform, version and build must match the proposed deployment.

```toml
[channels.production.source_evidence]
channel = "staging"
selection = "/var/lib/release-evidence/library/selection.json"
require_register = true
```

Both `deploy` and `promote` use the destination's policy. The selection must live outside the candidate checkout. Edition reads and reconciles it for each plan construction and binds its digest into the ordinary confirmation receipt. Successful outward runs record the selection and source artifact digests in the existing ledger's evidence field. Independent confirmation of the *new* destination needs a new observation once that destination has received the release.

`reconciled` exits 0. `failed`, `partial` and `historical-observation` exit 1. Invalid or substituted input exits 2.

### Use Register's export directly

Keep the Register evidence directory below the independently maintained selection's directory. Use the exact file digest received through the runner's authenticated delivery. Register's `edition-register.json` contains the five file pins, canonical IDs, lane, runner principal and executable revision. Edition resolves the five pins relative to that exported file.

```sh
edition evidence attach-register release.json measurements/edition-register.json "$TRUSTED_EXPORT_SHA256" > measured-release.json
edition evidence reconcile measured-release.json
```

Write the generated selection alongside the original so its relative paths retain their meaning. Attaching evidence checks its file hashes and subject and emits a selection even for a regression or an incomplete measurement. Reconciliation reports the verdict. Each sealed candidate trial must name the selected binary under `measured-artifact`. A different digest is rejected. Older measurements lacking the field remain partial. Authentication of the runner and selection of the expected export digest belong to the release authority.
