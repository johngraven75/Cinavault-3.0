import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, resolve } from "node:path";

const __dirname = dirname(fileURLToPath(import.meta.url));
const script = readFileSync(
  resolve(__dirname, "../scripts/prepare-wireguard.ps1"),
  "utf8",
);

// Run #30 failed with "The signed official WireGuard executable was not
// found in the extracted MSI" even though the official MSI (verified
// 2026-11-30: embedded #cab1.cab, wireguard.exe 9,257,080 bytes,
// ProductName WireGuard, signed by WireGuard LLC) contains the file. The
// script must therefore try more than one extraction route and, when all
// of them fail, say what each attempt actually produced.
test("WireGuard preparation tries 7-Zip, msiexec, and the embedded cab", () => {
  assert.match(script, /7z\.exe/);
  assert.match(script, /msiexec\.exe/);
  assert.match(script, /cab1\.cab/);
  assert.match(script, /expand\.exe/);
  assert.match(script, /WindowsInstaller\.Installer/);
});

test("WireGuard preparation logs the msiexec run and the extraction trees", () => {
  assert.match(script, /\/l\*v/);
  assert.match(script, /msiexec\.log/);
  assert.match(script, /tree holds/);
});

test("WireGuard preparation reports why a found binary was rejected", () => {
  assert.match(script, /Get-WireGuardBinaryRejectionReason/);
  assert.match(script, /Diagnostics:/);
  assert.match(script, /Test-OfficialWireGuardBinary/);
});
