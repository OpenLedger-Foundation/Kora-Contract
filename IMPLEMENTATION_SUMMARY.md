# Implementation Summary

This document summarizes the current implementation of the repository, organized by top-level area. Paths and module names below reflect the present tree.

## Repository Layout

- `apps/web/` — Next.js web application.
- `apps/web/treasury/` — Treasury web app (balances, transfers, and related treasury flows).
- `contracts/` — Soroban smart contracts and supporting crates.
- `contracts/fuzz/` — Fuzz testing harness for the contracts, including `contracts/fuzz/src/targets/` for individual fuzz targets.
- `packages/` — Shared TypeScript packages used across apps.
- `docs/` — Project documentation.

## Contracts

- `contracts/` — Core Soroban contract crates.
- `contracts/fuzz/` — Fuzz targets and harness; targets live under `contracts/fuzz/src/targets/`.

## Web Apps

- `apps/web/` — Main web application.
- `apps/web/treasury/` — Treasury application.

## Shared Packages

- `packages/` — Shared libraries and utilities consumed by the apps.

## Documentation

- `docs/` — Guides and reference material.
- `IMPLEMENTATION_SUMMARY.md` — This summary.
