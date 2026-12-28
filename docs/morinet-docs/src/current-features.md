---
type: Reference
title: Current features
description: Features present on the main branch (1.6.2 line) — not yet a published release.
generated:
  by: process:morinet-docs
  at: '2026-12-28T00:00:00Z'
---

# Current features

This page describes what the `main` branch (1.6.2 line) contains **right now**.
It is a snapshot of work in progress, not the announcement of a published
release — some items are delivered, others are explicitly still upcoming.

## Delivered on main

### Settings > General (admin only)

The General settings page is reserved to administrators. It covers:

- instance **name**, **logo** and **colors** (branding);
- interface **language**: French, English, Spanish and German, with
  **partial translations**; not all interface text is translated.

Saving detects **stale conflicts**: if the settings changed since the page was
loaded, the save is refused instead of silently overwriting newer values.

### Login page

The login page still uses the **generic, non-branded template**. Branding
settings do not (yet) apply to it.

### Edit auto-refresh

The editor offers an **auto-refresh** option with a value and a unit —
**minutes, hours, days or weeks**. Clearing the value **disables**
auto-refresh.

### Dead links report (Statistics)

After a vault **Refresh**, the Statistics section includes a **Dead links**
report. Scope and limits:

- it lists **internal wiki links only** — links that are missing or malformed;
- it performs **no network requests** and applies **no automatic fix**;
- it does **not** cover every markdown URL.

## Not delivered / upcoming

- **Offline reading of a vault** is not delivered.
- **Custom favicon** and a general **UI pass** are upcoming.
