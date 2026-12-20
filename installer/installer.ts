// m1online installer for Majesty (Majesty HD / Gold HD), any edition (Bun, compiled to a
// single .exe). It only adds the mod's own files to the player's existing install:
//   version.dll      the online-play hook (a pass-through proxy for the system version.dll)
//   m1online.ini     room code, player name (and optional settings)
// Any version.dll that was already there is kept as version.dll.m1online-backup and put
// back on uninstall. No game files are modified or shipped.
//
//   M1OnlineSetup.exe                       interactive menu
//   M1OnlineSetup.exe install [--dir D] [--room CODE] [--name NAME] [--relay host:port]
//   M1OnlineSetup.exe update [--dir D]      install the newest release from GitHub
//   M1OnlineSetup.exe uninstall [--dir D]

import { existsSync, readFileSync, writeFileSync, renameSync, unlinkSync, readdirSync } from "node:fs";
import { join, dirname } from "node:path";
import { createHash } from "node:crypto";
// Embedded into the compiled exe by `bun build --compile`.
import hookPath from "../hook/target/i686-pc-windows-msvc/release/m1online.dll" with { type: "file" };

const VERSION = "0.1.1";
const REPO = "Syenar/m1online";
const HOOK_NAME = "version.dll";
const INI = "m1online.ini";
const MARKER = "m1online"; // our DLL contains this string; used to recognise our own file
const EXES = ["MajestyHD.exe", "Majesty.exe"];

const args = process.argv.slice(2);
const flag = (n: string) => { const i = args.indexOf(`--${n}`); return i >= 0 ? args[i + 1] : undefined; };

function steamRoots(): string[] {
  const roots: string[] = [];
  for (const key of ["HKCU\\Software\\Valve\\Steam", "HKLM\\SOFTWARE\\WOW6432Node\\Valve\\Steam"]) {
    const out = regValues(key);
    for (const line of out.match(/(?:SteamPath|InstallPath)\s+REG_SZ\s+(.+)/g) ?? []) roots.push(line.replace(/.*REG_SZ\s+/, "").trim().replace(/\//g, "\\"));
  }
  return [...new Set(roots)];
}

const gameExe = (d: string) => EXES.find((e) => existsSync(join(d, e)));
// Majesty 2 also has "Majesty" in its folder name: it has Majesty2.exe and no MajestyHD.exe.
const isGameDir = (d: string) => !!d && !!gameExe(d) && !existsSync(join(d, "Majesty2.exe"));

function regValues(key: string, recursive = false): string {
  const r = Bun.spawnSync(["reg", "query", key, ...(recursive ? ["/s"] : [])]);
  return r.stdout.toString();
}

/// Finds Majesty installs: Steam (any library), GOG, retail and other installers that
/// register an uninstall entry, plus the usual folders.
function findGameDirs(): string[] {
  const found = new Set<string>();
  const add = (d: string) => { d = d.trim().replace(/[\\/]+$/, ""); if (isGameDir(d)) found.add(d); };

  for (const root of steamRoots()) {
    const libs = [root];
    const vdf = join(root, "steamapps", "libraryfolders.vdf");
    if (existsSync(vdf)) {
      for (const m of readFileSync(vdf, "utf8").matchAll(/"path"\s+"([^"]+)"/g)) libs.push(m[1]!.replace(/\\\\/g, "\\"));
    }
    for (const lib of libs) {
      const common = join(lib, "steamapps", "common");
      if (!existsSync(common)) continue;
      for (const sub of readdirSync(common)) if (/majesty/i.test(sub)) add(join(common, sub));
    }
  }
  for (const key of ["HKLM\\SOFTWARE\\WOW6432Node\\GOG.com\\Games", "HKLM\\SOFTWARE\\GOG.com\\Games"]) {
    for (const block of regValues(key, true).split(/\r?\n\r?\n/)) {
      if (!/majesty/i.test(block)) continue;
      for (const m of block.matchAll(/^\s*(?:path|exe|workingDir)\s+REG_SZ\s+(.+)$/gim)) add(m[1]!.replace(/\\[^\\]*\.exe$/i, ""));
    }
  }
  for (const key of [
    "HKLM\\SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
    "HKLM\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
    "HKCU\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
  ]) {
    for (const block of regValues(key, true).split(/\r?\n\r?\n/)) {
      if (!/DisplayName\s+REG_SZ\s+.*majesty/i.test(block)) continue;
      const loc = block.match(/InstallLocation\s+REG_SZ\s+(.+)/i);
      if (loc) add(loc[1]!);
    }
  }
  for (const base of [process.env["ProgramFiles(x86)"], process.env.ProgramFiles, "C:\\Games", "D:\\Games", "C:\\GOG Games", "D:\\GOG Games"]) {
    if (!base || !existsSync(base)) continue;
    for (const sub of ["Majesty HD", "Majesty Gold HD", "Majesty Gold", "Majesty", "GOG Galaxy\\Games\\Majesty Gold HD"]) add(join(base, sub));
  }
  add(process.cwd());
  add(dirname(process.execPath));
  return [...found];
}

function browseForFolder(): string {
  const ps = [
    "Add-Type -AssemblyName System.Windows.Forms;",
    "$d = New-Object System.Windows.Forms.FolderBrowserDialog;",
    "$d.Description = 'Select your Majesty folder (the one that contains MajestyHD.exe)';",
    "if ($d.ShowDialog() -eq 'OK') { $d.SelectedPath }",
  ].join(" ");
  return Bun.spawnSync(["powershell", "-NoProfile", "-STA", "-Command", ps]).stdout.toString().trim();
}

const isOurs = (file: string) => existsSync(file) && readFileSync(file).includes(Buffer.from(MARKER));

function readIni(dir: string): Record<string, string> {
  const f = join(dir, INI);
  const out: Record<string, string> = {};
  if (existsSync(f)) for (const l of readFileSync(f, "utf8").split(/\r?\n/)) {
    const m = l.match(/^\s*([a-z0-9_]+)\s*=\s*(.*)$/i); if (m) out[m[1]!.toLowerCase()] = m[2]!.trim();
  }
  return out;
}

function writeIni(dir: string, cfg: { relay: string; room: string; name: string; listed?: string; update?: string }) {
  const text = [
    "# Majesty online play (m1online). Everyone with the same room code sees each",
    "# other's games in the multiplayer screen (Internet TCP/IP). Room PUBLIC is the open lobby.",
    "# No server is needed. Optional: relay=host:port to use your own relay server.",
    `relay=${cfg.relay}`,
    `room=${cfg.room}`,
    `name=${cfg.name}`,
    "# listed=1 shows your room in the server browser (PUBLIC is always listed)",
    `listed=${cfg.listed ?? ""}`,
    "# update=0 stops the game from installing new versions of the mod by itself",
    `update=${cfg.update ?? "1"}`,
    "# set enabled=0 to play plain LAN only",
    "enabled=1",
    "verbose=0",
    "",
  ].join("\r\n");
  writeFileSync(join(dir, INI), text);
}

function ask(q: string, def = ""): string {
  const a = prompt(def ? `${q} [${def}]:` : `${q}:`);
  return (a ?? "").trim() || def;
}

function randomRoom() {
  const abc = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
  return Array.from(crypto.getRandomValues(new Uint8Array(6)), (b) => abc[b % abc.length]).join("");
}

function pickDir(): string {
  const d = flag("dir");
  if (d) { if (!isGameDir(d)) throw new Error(`MajestyHD.exe not found in ${d}`); return d; }
  const dirs = findGameDirs();
  if (dirs.length === 1) return dirs[0]!;
  if (dirs.length > 1) {
    dirs.forEach((x, i) => console.log(`  ${i + 1}) ${x}`));
    return dirs[Number(ask("Which install", "1")) - 1] ?? dirs[0]!;
  }
  console.log("Could not find Majesty automatically. Pick the folder that contains MajestyHD.exe.");
  let manual = browseForFolder();
  if (!manual) manual = ask("Or paste the folder path here");
  if (!isGameDir(manual)) throw new Error(`MajestyHD.exe not found in ${manual}`);
  return manual;
}

function gameRunning() {
  const out = Bun.spawnSync(["tasklist", "/NH"]).stdout.toString().toLowerCase();
  return EXES.some((e) => out.includes(e.toLowerCase()));
}

// ------------------------------------------------------------------ DirectPlay
// Majesty's multiplayer is built on DirectPlay, a Windows component that is off by default
// on Windows 8 and later.

const directPlayInstalled = () => existsSync(join(process.env.SystemRoot ?? "C:\\Windows", "SysWOW64", "dplayx.dll")) || existsSync(join(process.env.SystemRoot ?? "C:\\Windows", "System32", "dplayx.dll"));

function ensureDirectPlay(interactive: boolean) {
  if (directPlayInstalled()) return;
  console.log("\nMajesty's multiplayer needs DirectPlay, a Windows component that is turned off on this PC.");
  if (interactive && !/^y/i.test(ask("Turn it on now? Windows asks for permission (y/n)", "y"))) {
    console.log("Skipped. Turn it on later in: Windows Features > Legacy Components > DirectPlay.");
    return;
  }
  const cmd = "Start-Process dism.exe -Verb RunAs -Wait -ArgumentList '/online','/enable-feature','/featurename:DirectPlay','/all','/norestart'";
  Bun.spawnSync(["powershell", "-NoProfile", "-Command", cmd]);
  console.log(directPlayInstalled() ? "DirectPlay is on." : "DirectPlay is still off. Turn it on in: Windows Features > Legacy Components > DirectPlay.");
}

// ------------------------------------------------------------------ install / update

function putHook(dir: string, bytes: Uint8Array) {
  const target = join(dir, HOOK_NAME);
  const backup = target + ".m1online-backup";
  if (existsSync(target) && !isOurs(target) && !existsSync(backup)) {
    renameSync(target, backup);
    console.log(`Kept your existing ${HOOK_NAME} as ${backup}`);
  }
  writeFileSync(target, bytes);
}

async function install(dir: string, interactive: boolean) {
  if (gameRunning()) throw new Error("Majesty is running. Close it and try again.");
  const old = readIni(dir);
  const cfg = {
    relay: flag("relay") ?? old.relay ?? "",
    room: (flag("room") ?? (interactive
      ? ask("Room code (PUBLIC = open lobby; type any code, e.g. " + randomRoom() + ", to play only with friends who use it)", old.room || "PUBLIC")
      : old.room || "PUBLIC")).toUpperCase(),
    name: flag("name") ?? (interactive ? ask("Your player name", old.name || process.env.USERNAME || "Player") : old.name || process.env.USERNAME || "Player"),
  };
  putHook(dir, new Uint8Array(await Bun.file(hookPath).arrayBuffer()));
  writeIni(dir, { ...cfg, listed: old.listed, update: old.update });
  registerJoinLinks(dir);
  ensureDirectPlay(interactive);
  console.log(`\nInstalled m1online ${VERSION} into ${dir}`);
  console.log(`  room:  ${cfg.room}\n  name:  ${cfg.name}${cfg.relay ? `\n  relay: ${cfg.relay}` : ""}`);
  console.log("\nStart the game normally, open Multiplayer, pick the Internet TCP/IP connection, and host or join.");
  console.log("Leave the IP address empty when the game asks for one. Everyone with the same room code shows up as if on your LAN.");
  console.log("Server browser: https://syenar.github.io/m1online/ (its Join buttons now work on this PC).");
  console.log("The mod updates itself from GitHub when the game starts. Run this setup again to change room or name, or to uninstall.");
}

type Release = { tag_name: string; assets: { name: string; browser_download_url: string; digest?: string | null }[] };

const parseVersion = (v: string) => v.replace(/^v/i, "").split(/[.\-+]/).slice(0, 3).map((x) => Number(x) || 0);
const newer = (a: string, b: string) => {
  const x = parseVersion(a), y = parseVersion(b);
  for (let i = 0; i < 3; i++) if ((x[i] ?? 0) !== (y[i] ?? 0)) return (x[i] ?? 0) > (y[i] ?? 0);
  return false;
};

/// The version of the installed hook, from the version string it carries.
function installedVersion(dir: string): string | null {
  const f = join(dir, HOOK_NAME);
  if (!isOurs(f)) return null;
  const m = readFileSync(f).toString("latin1").match(/m1online\/(\d+\.\d+\.\d+)/);
  return m ? m[1]! : null;
}

async function update(dir: string) {
  if (gameRunning()) throw new Error("Majesty is running. Close it and try again (the game also updates the mod by itself when it starts).");
  // Newest release, pre-releases included (that's how this project ships).
  const res = await fetch(`https://api.github.com/repos/${REPO}/releases?per_page=5`, { headers: { Accept: "application/vnd.github+json" } });
  if (!res.ok) throw new Error(`GitHub answered ${res.status}`);
  const rel = ((await res.json()) as Release[])[0];
  if (!rel) { console.log("No releases yet."); return; }
  const have = installedVersion(dir) ?? VERSION;
  console.log(`Installed: ${have}   Latest: ${rel.tag_name}`);
  if (!newer(rel.tag_name, have)) { console.log("You have the latest version."); return; }
  const asset = rel.assets.find((a) => a.name === "m1online.dll");
  if (!asset) throw new Error(`release ${rel.tag_name} has no m1online.dll`);
  const bytes = new Uint8Array(await (await fetch(asset.browser_download_url)).arrayBuffer());
  const want = asset.digest?.replace(/^sha256:/, "").toLowerCase();
  if (want && createHash("sha256").update(bytes).digest("hex") !== want) throw new Error("download is damaged (checksum mismatch)");
  if (!Buffer.from(bytes).includes(Buffer.from(MARKER))) throw new Error("download is not an m1online DLL");
  putHook(dir, bytes);
  console.log(`Updated to ${rel.tag_name}.`);
}

// ------------------------------------------------------------------ server browser links
// The server browser's Join buttons are m1online://join/ROOM links. They run a small
// script in the game folder that sets the room in m1online.ini and starts the game.

const JOIN_SCRIPT = "m1online-join.ps1";

const joinScript = (dir: string, exe: string) => `# m1online: handles m1online://join/ROOM links from the server browser.
param([string]$Link)
$dir = '${dir.replace(/'/g, "''")}'
Add-Type -AssemblyName System.Windows.Forms
if ($Link -notmatch '^m1online://join/([A-Za-z0-9_-]{1,16})/?(\\?listed=1)?$') {
  [System.Windows.Forms.MessageBox]::Show("Not a valid m1online link: $Link", "m1online") | Out-Null; exit 1
}
$room = $Matches[1].ToUpper(); $listed = [bool]$Matches[2]
if (Get-Process ${exe.replace(/\.exe$/i, "")} -ErrorAction SilentlyContinue) {
  [System.Windows.Forms.MessageBox]::Show("Close Majesty first, then click Join again.", "m1online") | Out-Null; exit 1
}
$ini = Join-Path $dir '${INI}'
$lines = if (Test-Path $ini) { @(Get-Content $ini) } else { @() }
$lines = @($lines | Where-Object { $_ -notmatch '^\\s*(room|listed)\\s*=' })
$lines += "room=$room"
$lines += "listed=$(if ($listed -or $room -eq 'PUBLIC') { 1 } else { '' })"
Set-Content -Path $ini -Value $lines
Start-Process -FilePath (Join-Path $dir '${exe}') -WorkingDirectory $dir
`;

function registerJoinLinks(dir: string) {
  writeFileSync(join(dir, JOIN_SCRIPT), joinScript(dir, gameExe(dir) ?? "MajestyHD.exe"));
  const base = "HKCU\\Software\\Classes\\m1online";
  const cmd = `powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File "${join(dir, JOIN_SCRIPT)}" "%1"`;
  Bun.spawnSync(["reg", "add", base, "/ve", "/d", "URL:m1online", "/f"]);
  Bun.spawnSync(["reg", "add", base, "/v", "URL Protocol", "/d", "", "/f"]);
  Bun.spawnSync(["reg", "add", `${base}\\shell\\open\\command`, "/ve", "/d", cmd, "/f"]);
}

function uninstall(dir: string) {
  if (gameRunning()) throw new Error("Majesty is running. Close it and try again.");
  const target = join(dir, HOOK_NAME);
  const backup = target + ".m1online-backup";
  if (isOurs(target)) unlinkSync(target);
  if (existsSync(backup)) renameSync(backup, target);
  for (const f of [INI, "m1online.log", "m1online-update.txt", JOIN_SCRIPT, `${HOOK_NAME}.old`, `${HOOK_NAME}.new`]) if (existsSync(join(dir, f))) unlinkSync(join(dir, f));
  Bun.spawnSync(["reg", "delete", "HKCU\\Software\\Classes\\m1online", "/f"]);
  console.log(`Removed m1online from ${dir}. The game is back to stock.`);
}

async function main() {
  console.log(`Majesty online play (m1online) ${VERSION}\n`);
  let cmd = args[0];
  const interactive = !cmd;
  const dir = pickDir();
  const v = installedVersion(dir);
  console.log(`Game folder: ${dir}`);
  console.log(`Status: ${v ? `installed (${v})` : isOurs(join(dir, HOOK_NAME)) ? "installed" : "not installed"}\n`);
  if (!cmd) {
    console.log("  1) Install or change settings\n  2) Update to the newest version\n  3) Uninstall\n  4) Quit");
    cmd = { "1": "install", "2": "update", "3": "uninstall" }[ask("Choose", "1")] ?? "quit";
  }
  if (cmd === "install") await install(dir, interactive);
  else if (cmd === "update") await update(dir);
  else if (cmd === "uninstall") uninstall(dir);
}

try {
  await main();
} catch (e) {
  console.error(`\nError: ${(e as Error).message}`);
  process.exitCode = 1;
}
if (!args.length) prompt("\nPress Enter to close.");
