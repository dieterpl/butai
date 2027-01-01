// The desktop app: the browser client in a window of its own.
//
// Everything that matters keeps running without it. The daemon belongs to
// `butai.exe`, which is installed on its own beside this app, so closing the
// window leaves the agents working and `butai` in a terminal finds the same
// projects.

import { app, BrowserWindow, clipboard, dialog, Menu, nativeTheme, shell } from "electron";
import { spawn } from "node:child_process";
import { existsSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { useTransport } from "../../web/server/transport.ts";
import { Butai, steps, type Invite, type ServiceStatus, type Update } from "./butai.ts";
import { nodeTransport } from "./node-transport.ts";
import { COOKIE, serve } from "./serve.ts";

const PORT = 47_811;
const WINDOWS = process.platform === "win32";

const resources = app.isPackaged ? process.resourcesPath : join(dirname(fileURLToPath(import.meta.url)), "..");
let butai = new Butai(process.env.BUTAI_BIN ?? (WINDOWS ? join(resources, "bin", "butai.exe") : "butai"));
/** The one this app came with, whose version is therefore the app's. */
const bundled = butai;
let window: BrowserWindow | undefined;

if (!app.requestSingleInstanceLock()) {
  app.quit();
} else {
  app.on("second-instance", () => {
    if (window?.isMinimized()) window.restore();
    window?.focus();
  });
  app.on("window-all-closed", () => app.quit());
  app
    .whenReady()
    .then(start)
    .catch((e: unknown) => {
      dialog.showErrorBox("butai could not start", e instanceof Error ? e.message : String(e));
      app.quit();
    });
}

async function start(): Promise<void> {
  nativeTheme.themeSource = "dark"; // the title bar and menu, to match the page
  if (WINDOWS && app.isPackaged) await installCommandLine();
  await butai.run(["ls"]); // starts the daemon when there is none
  const { endpoint } = await butai.json<{ endpoint: string }>(["whoami"]);

  useTransport(nodeTransport);
  process.env.BUTAI_SOCKET = endpoint;
  process.env.BUTAI_WEB_DIST = app.isPackaged ? join(resources, "web") : join(resources, "..", "web", "dist");
  // Only now: it reads both of those as it loads.
  const { handle } = await import("../../web/server/handle.ts");
  const served = await serve(handle, PORT);

  window = new BrowserWindow({
    width: 1360,
    height: 860,
    minWidth: 720,
    minHeight: 480,
    title: "butai",
    backgroundColor: "#0b0e13",
  });
  await window.webContents.session.cookies.set({
    url: served.url,
    name: COOKIE,
    value: served.secret,
    httpOnly: true,
    sameSite: "strict",
  });
  keepInside(window, served.url);
  Menu.setApplicationMenu(menu());
  await window.loadURL(served.url);

  if (WINDOWS && app.isPackaged) {
    await offerRemoteAccess();
    void lookForUpdate(false);
    setInterval(() => void lookForUpdate(false), 24 * 60 * 60 * 1000);
  }
}

/** Links go to the real browser. Nothing but butai is ever shown in here. */
function keepInside(w: BrowserWindow, home: string): void {
  const openOutside = (url: string) => {
    if (/^https?:\/\//.test(url)) void shell.openExternal(url);
  };
  w.webContents.setWindowOpenHandler(({ url }) => {
    openOutside(url);
    return { action: "deny" };
  });
  w.webContents.on("will-navigate", (event, url) => {
    if (url.startsWith(home)) return;
    event.preventDefault();
    openOutside(url);
  });
  w.webContents.session.setPermissionRequestHandler((_wc, permission, allow) => {
    allow(["clipboard-read", "clipboard-sanitized-write", "notifications", "fullscreen"].includes(permission));
  });
}

// No shortcuts on any of these. Ctrl+R and Ctrl+W belong to the terminal in the
// window, and a menu that took them would reload or close it instead.
function menu(): Menu {
  const view = (label: string, run: (w: BrowserWindow) => void) => ({
    label,
    click: () => {
      if (window) run(window);
    },
  });
  return Menu.buildFromTemplate([
    ...(WINDOWS
      ? [
          {
            label: "Connect",
            submenu: [
              { label: "Connect another computer…", click: () => void connectAnother() },
              { label: "Copy SSH config", click: () => void copySshConfig() },
              { label: "Turn off remote access…", click: () => void turnOff() },
            ],
          },
          {
            label: "Update",
            submenu: [
              { label: "Check for updates…", click: () => void lookForUpdate(true) },
              { label: `This is butai ${app.getVersion()}`, enabled: false },
            ],
          },
        ]
      : []),
    {
      label: "View",
      submenu: [
        view("Larger", (w) => w.webContents.setZoomLevel(w.webContents.getZoomLevel() + 0.5)),
        view("Smaller", (w) => w.webContents.setZoomLevel(w.webContents.getZoomLevel() - 0.5)),
        view("Actual size", (w) => w.webContents.setZoomLevel(0)),
        { type: "separator" },
        view("Full screen", (w) => w.setFullScreen(!w.isFullScreen())),
        view("Reload", (w) => w.webContents.reload()),
        view("Developer tools", (w) => w.webContents.toggleDevTools()),
      ],
    },
  ]);
}

// ── Windows: the command line, and reaching this PC from another one ────────

/** Put `butai.exe` in place, asking first if that interrupts anything. */
async function installCommandLine(): Promise<void> {
  const { interrupts } = await butai.json<{ interrupts: boolean }>(["service", "place", "--check"]);
  const agreed = existsSync(agreedToUpdate());
  rmSync(agreedToUpdate(), { force: true });
  if (interrupts && !agreed) {
    const { response } = await dialog.showMessageBox({
      type: "question",
      title: "butai",
      message: "Finish updating butai?",
      detail:
        "butai is running in the background. Updating restarts it: your projects come back, " +
        "but agents and commands that are running now are stopped.",
      buttons: ["Update now", "Later"],
      cancelId: 1,
    });
    if (response === 1) return;
  }
  const { path } = await butai.json<{ path: string }>(["service", "place"]);
  butai = new Butai(path);
}

// ── Windows: a newer version of all of it ───────────────────────────────────

/** Left by the version that asked, for the one that starts after it. */
const agreedToUpdate = () => join(app.getPath("userData"), "update-agreed");
let updating = false;

/** Offer a newer release, and install it. Says nothing else unless `asked` to. */
async function lookForUpdate(asked: boolean): Promise<void> {
  if (updating || !window) return;
  updating = true;
  let tell = asked;
  try {
    const find = ["update", "--installer"];
    const found = await bundled.json<Update>([...find, "--check", ...(asked ? [] : ["--unasked"])]);
    if (!found.update_available) {
      if (asked) {
        await dialog.showMessageBox(window, {
          type: "info",
          title: "butai",
          message: "You have the newest butai",
          detail: `This is ${found.current}.`,
          buttons: ["OK"],
        });
      }
      return;
    }
    const { response } = await dialog.showMessageBox(window, {
      type: "question",
      title: "butai",
      message: `butai ${found.latest} is available`,
      detail:
        `You have ${found.current}. butai downloads the new one (about 130 MB), closes, and opens ` +
        "again. Your projects come back, but agents and commands that are running then are stopped.",
      buttons: ["Update", "Later"],
      cancelId: 1,
    });
    if (response === 1) return;
    tell = true;

    window.setProgressBar(2); // moving, with no end in sight
    const { installer } = await bundled.json<Update>(find);
    if (!installer) return;
    writeFileSync(agreedToUpdate(), "");
    // What electron-builder's installer takes for "replace, silently, and start
    // it again". It waits for this app to be gone.
    spawn(installer, ["--updated", "/S", "--force-run"], { detached: true, stdio: "ignore" }).unref();
    app.quit();
  } catch (e) {
    // Being offline is not news. Somebody who asked, or said yes, is told.
    if (tell) failed("butai could not be updated", e);
    else console.error(e);
  } finally {
    window?.setProgressBar(-1);
    updating = false;
  }
}

const asked = () => join(app.getPath("userData"), "remote-access-asked");

async function offerRemoteAccess(): Promise<void> {
  if (existsSync(asked())) return;
  if ((await butai.json<ServiceStatus>(["service", "status"])).installed) return;
  const turnedOn = await turnOn();
  // A failure is not an answer; ask again next time.
  if (turnedOn !== "failed") writeFileSync(asked(), "");
}

async function turnOn(): Promise<"on" | "no" | "failed"> {
  const { response, checkboxChecked } = await dialog.showMessageBox(window!, {
    type: "question",
    title: "butai",
    message: "Use this PC from your other computers?",
    detail:
      "butai then keeps running in the background and your other computers can connect to it " +
      "over SSH, from this network or over Tailscale. Each one needs a code from you first.\n\n" +
      "Windows will ask for permission once.",
    checkboxLabel: "Also when nobody is signed in (asks for your Windows password)",
    buttons: ["Turn on", "Not now"],
    cancelId: 1,
  });
  if (response === 1) return "no";
  try {
    await show(await butai.json<Invite>(["service", "install", ...(checkboxChecked ? ["--at-boot"] : [])]));
    return "on";
  } catch (e) {
    failed("Remote access could not be turned on", e);
    return "failed";
  }
}

async function connectAnother(): Promise<void> {
  try {
    const { answering } = await butai.json<ServiceStatus>(["service", "status"]);
    if (answering) await show(await butai.json<Invite>(["service", "pair"]));
    else await turnOn();
  } catch (e) {
    failed("Could not make a code", e);
  }
}

/** For a computer that is connected already, so without making a code. */
async function copySshConfig(): Promise<void> {
  try {
    const { name, ssh_config } = await butai.json<Pick<Invite, "name" | "ssh_config">>(["service", "ssh-config"]);
    clipboard.writeText(ssh_config);
    await dialog.showMessageBox(window!, {
      type: "info",
      title: "butai",
      message: "Copied",
      detail:
        `Add this to ~/.ssh/config on the other computer. ` +
        `Then "ssh ${name}" works there, and Alt+H in butai lists ${name}.\n\n${ssh_config}`,
      buttons: ["OK"],
    });
  } catch (e) {
    failed("Could not copy the SSH config", e);
  }
}

async function turnOff(): Promise<void> {
  const { response } = await dialog.showMessageBox(window!, {
    type: "question",
    title: "butai",
    message: "Turn off remote access?",
    detail:
      "Other computers can no longer connect. butai restarts: your projects come back, but " +
      "agents and commands that are running now are stopped.",
    buttons: ["Turn off", "Cancel"],
    cancelId: 1,
  });
  if (response === 1) return;
  try {
    await butai.run(["service", "uninstall"]);
    await butai.run(["ls"]);
  } catch (e) {
    failed("Remote access could not be turned off", e);
  }
}

async function show(invite: Invite): Promise<void> {
  const { response } = await dialog.showMessageBox(window!, {
    type: "info",
    title: "butai",
    message: "Connect another computer",
    detail: steps(invite),
    buttons: ["Done", "Copy command", "Copy SSH config"],
    cancelId: 0,
  });
  if (response === 0) return;
  clipboard.writeText(response === 1 ? invite.command : invite.ssh_config);
  await show(invite);
}

function failed(message: string, e: unknown): void {
  void dialog.showMessageBox(window!, {
    type: "error",
    title: "butai",
    message,
    detail: e instanceof Error ? e.message : String(e),
  });
}
