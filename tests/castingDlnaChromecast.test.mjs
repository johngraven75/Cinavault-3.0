// Contract test: real DLNA + Chromecast casting (casting/dlna-chromecast).
// No physical device is available in CI, so this test asserts the wiring
// and the static shape of the implementation: the backend exposes the new
// control-URL fields and the CastV2/DLNA code paths, the frontend type
// carries the new fields, and the dead npm castv2-client path is not the
// route the app uses (start_casting goes through the backend commands).
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync, existsSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const read = (rel) => readFileSync(join(root, rel), "utf8");

test("casting backend exposes DLNA control URLs on the device", () => {
  const casting = read("src-tauri/src/casting.rs");
  assert.match(casting, /pub control_url: Option<String>/);
  assert.match(casting, /pub rendering_control_url: Option<String>/);
  assert.match(casting, /#\[serde\(rename_all = "camelCase"\)\]/);
});

test("casting backend fetches device descriptions for AVTransport URLs", () => {
  const casting = read("src-tauri/src/casting.rs");
  assert.match(casting, /fn fetch_description/);
  assert.match(casting, /service_control_url\(&xml, "AVTransport:"\)/);
  assert.match(casting, /service_control_url\(&xml, "RenderingControl:"\)/);
  assert.match(casting, /xml_text\(&xml, "friendlyName"\)/);
});

test("casting discovery runs SSDP and mDNS in parallel and parses mDNS", () => {
  const casting = read("src-tauri/src/casting.rs");
  assert.match(casting, /std::thread::scope/);
  assert.match(casting, /fn parse_mdns_packet/);
  assert.match(casting, /MdnsRdata::Srv/);
  assert.match(casting, /MdnsRdata::Txt/);
});

test("casting backend plays DLNA via SOAP SetAVTransportURI + Play", () => {
  const casting = read("src-tauri/src/casting.rs");
  assert.match(casting, /fn start_dlna/);
  assert.match(casting, /"SetAVTransportURI"/);
  assert.match(casting, /"Play"/);
  assert.match(casting, /fn didl_lite/);
  assert.match(casting, /fn soap_post/);
  assert.match(casting, /fn format_rel_time/);
  assert.match(casting, /"Seek"/);
  assert.match(casting, /"SetVolume"/);
});

test("casting backend drives Chromecast through the native CastV2 bridge", () => {
  const casting = read("src-tauri/src/casting.rs");
  assert.match(casting, /castv2::load_media/);
  assert.match(casting, /castv2::set_playing/);
  assert.match(casting, /castv2::seek/);
  assert.match(casting, /castv2::stop/);
  assert.match(casting, /castv2::set_volume/);
  // The old stub errors must be gone: Chromecast no longer errors out with
  // the "bundled Cast bridge service" message, and the DLNA arm now calls
  // start_dlna instead of returning the "requires metadata" error.
  assert.doesNotMatch(casting, /bundled Cast bridge service/);
  assert.match(casting, /start_dlna\(&session_for_spawn\)/);
});

test("CastV2 bridge uses blocking rustls TLS with a device-cert verifier", () => {
  assert.equal(existsSync(join(root, "src-tauri/src/castv2.rs")), true);
  const bridge = read("src-tauri/src/castv2.rs");
  assert.match(bridge, /with_custom_certificate_verifier/);
  assert.match(bridge, /StreamOwned::new/);
  assert.match(bridge, /DEFAULT_MEDIA_RECEIVER_APP_ID/);
  assert.match(bridge, /"CC1AD845"/);
  assert.match(bridge, /fn load_media/);
  assert.match(bridge, /fn set_playing/);
  assert.match(bridge, /fn seek/);
  assert.match(bridge, /fn stop/);
  assert.match(bridge, /fn set_volume/);
});

test("casting dependencies are pinned to the locked rustls versions", () => {
  const cargo = read("src-tauri/Cargo.toml");
  assert.match(cargo, /rustls = \{ version = "0\.23\.43"/);
  assert.match(cargo, /rustls-pki-types = "1\.15\.1"/);
  const lock = read("src-tauri/Cargo.lock");
  assert.match(lock, /name = "rustls"\nversion = "0\.23\.43"/);
  assert.match(lock, /name = "rustls-pki-types"\nversion = "1\.15\.1"/);
});

test("frontend CastingDevice carries the DLNA control URLs", () => {
  const service = read("src/services/castingService.ts");
  assert.match(service, /controlUrl\?: string;/);
  assert.match(service, /renderingControlUrl\?: string;/);
});

test("casting contract test is wired into npm test", () => {
  const pkg = JSON.parse(read("package.json"));
  assert.match(pkg.scripts.test, /tests\/castingDlnaChromecast\.test\.mjs/);
  assert.match(pkg.scripts["test:all"], /tests\/castingDlnaChromecast\.test\.mjs/);
});
