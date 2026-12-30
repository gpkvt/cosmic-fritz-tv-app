# Recording overhaul — implementation plan

This document tracks the staged recording-management work.

## Step 1 — editable series rules

- Allow an EPG programme to seed a series rule without forcing the full EPG title to be the match title.
- Let the user edit the search title before saving and later edit it at any time.
- Support every day or one selected weekday; default the weekday to the selected programme's local weekday.
- Make the weekday editable later without deleting/recreating the rule.
- Keep channel scoping and existing scheduled occurrences intact.
- Match conservatively and case-insensitively; avoid broad substring matches that can record unrelated programmes.
- Existing rules migrate to all-days with their existing title unchanged.

## Step 2 — episode metadata

- Per-recording tags and retention policy.
- Series-level defaults inherited by newly scheduled episodes, with per-episode overrides.
- Preserve existing global retention preferences.

## Step 3 — recordings library

- Group recordings by series and expose upcoming, active, completed and interrupted states.
- Improve search/filtering, deletion affordances and bulk management.
- Never allow deletion of an active capture.

## Step 4 — non-destructive editor and advert removal

- Mark beginning/end trims and multiple independent advert-break ranges.
- Keep the original transport-stream recording unchanged.
- Produce an edited copy using stream-aware remuxing; preserve A/V sync and avoid transcoding where possible.
- Validate cut boundaries against transport-stream packet/keyframe constraints.

## Step 5 — integration and validation

- Additive SQLite migrations with existing data preserved.
- Scheduler, playback, UI and file lifecycle regression tests.
- Validate tuner/capture behavior remains independent of playback and never blocks live media delivery.

Each implementation step will be delivered in its own pull request targeting `main`.
