# Country & Regional Bandplan Profiles (`profiles/`)

`open-hf-2800` uses standalone TOML profiles (`schema_version = 1`) to configure regional HF/VHF band allocations, voluntary bandplan bandwidth tiers (`500 Hz` narrow vs. `2.7`/`2.8 kHz` wide), legal statutory TX limits, calling frequency presets, and station identification intervals.

## Shipped Profiles

| ID | Region | Summary |
| :--- | :---: | :--- |
| `us-fcc` | IARU 2 | US FCC Part 97 legal subbands (2.8 kHz max, 60m discrete channels, § 97.221 ACDS, 10-min ID). Default. |
| `uk-rsgb` | IARU 1 | UK Ofcom Amateur Radio Licence & RSGB HF Band Plan (2.7 kHz wide & 500 Hz narrow tiers, UK 60m bandlets, 4m, 15-min ID). |
| `iaru-r1` | IARU 1 | General IARU Region 1 HF bandplan (Europe, Africa, Middle East, Northern Asia, WRC-15 60m). |
| `iaru-r2` | IARU 2 | General IARU Region 2 HF bandplan (Americas outside the US, WRC-15 60m). |
| `iaru-r3` | IARU 3 | General IARU Region 3 HF bandplan (Asia-Pacific, WRC-15 60m). |
| `unrestricted` | Global | Operator-responsibility mode: no statutory subband locks; keeps IBP beacon keep-out warnings and editable presets. |

For the full side-by-side Wide vs. Narrow+OHFD calling-frequency table across all six profiles, see [docs/08-operator-setup-guide.md §6](../docs/08-operator-setup-guide.md#6-recommended-operating-frequencies--regional-bandplan-profiles).

## Enforcement Tiers (`legal` vs. `bandplan`)

- **`enforcement = "legal"`:** Statutory/licence requirement (for example, US 47 CFR § 97.305(c) phone/data subband splits, US § 97.303(h) 60m channels, or UK Ofcom 60m bandlets). Always enforced as a hard TX guard in `ohf-l2`.
- **`enforcement = "bandplan"`:** Voluntary national/IARU bandplan guidance (for example, RSGB 80m `3.570–3.600 MHz` ≤ 500 Hz digimodes, or NCDXF/IARU beacon keep-outs). By default this displays a non-blocking coaching alert with a one-click **Switch to 500 Hz Narrow** action; operators who want strict automatic protection can enable **Enforce bandplan bandwidth limits** (`--enforce-bandplan`).
- **`mode_enforcement` (optional):** Overrides the enforcement tier specifically for emission-mode mismatches (e.g., on US 30m, phone is legally prohibited while 500 Hz bandwidth is bandplan etiquette).

## Three-Tier Local Layering

At runtime `ohf-gui`, `ohf-tui`, and `ohf-modemd` load profiles from three tiers (highest precedence wins):

1. **Custom** — `<data_dir>/profiles/custom/*.toml` (user-created or cloned via **Duplicate & Customize**; never overwritten without explicit confirmation / `--force`).
2. **Verified** — `<data_dir>/profiles/verified/*.toml` (synced via **Check for Verified Profiles** from `raw.githubusercontent.com/NT7S/open-hf-2800/main/profiles/`). Each file's SHA-256 is checked against `profiles/manifest.json` fetched from the same `main` branch over HTTPS; this protects against download corruption or truncation, while source authenticity relies on GitHub HTTPS transport and repository write controls rather than an offline detached signature.
3. **Built-in** — embedded directly in the binary from this directory (always available offline).

## Contributing a Verified Country Profile

1. Copy one of the regional baselines (`iaru-r1.toml`, `iaru-r2.toml`, or `iaru-r3.toml`) to `profiles/<cc>-<authority>.toml` (lowercase `[a-z0-9-]`, e.g. `de-darc.toml`, `ca-ised.toml`, `au-acma.toml`, `jp-jarl.toml`).
2. Fill in `authority`, `source_url`, `effective_date`, `revision`, `[rules]`, and per-band `[[bands]]` / `[[bands.segments]]` / `[[bands.calling]]` entries.
3. Update `profiles/manifest.json` with the new entry and its `sha256sum`. When you change an existing profile, also bump its `revision` (in the `.toml` and the manifest): sync treats a copy with the same revision as current, so a changed file under an old revision never reaches stations that already have it. Once a revision is on `main`, add it to `PUBLISHED_PROFILE_REVISIONS` in `native/crates/ohf-proto/src/bandplan.rs`.
4. Run `cargo test -p ohf-proto` (or open a PR so CI runs the automated manifest + schema + preset containment checks). Once reviewed and merged to `main`, users can fetch the verified profile directly in-app without waiting for a binary release.
