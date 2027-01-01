// Talking to `butai.exe`, which does all the work on the machine itself.

import { execFile } from "node:child_process";
import { homedir } from "node:os";

/** What `butai --json service pair` and `service install` answer. */
export interface Invite {
  destination: string;
  other_destinations: string[];
  command: string;
  code: string;
  expires_in: number;
  fingerprint: string;
  port: number;
  /** What `ssh_config` calls this PC. */
  name: string;
  /** An entry for `~/.ssh/config` on the other computer. */
  ssh_config: string;
}

export interface ServiceStatus {
  installed: boolean;
  answering: boolean;
  port: number | null;
  paired_keys: number;
}

/** What `butai --json update --installer` answers. */
export interface Update {
  current: string;
  update_available: boolean;
  latest: string | null;
  /** Where the installer is, once it was asked for and not only checked. */
  installer: string | null;
}

// A butai started from inside a butai pane would inherit that pane's daemon.
const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !/^BUTAI(_(?!HOME$)|$)/.test(k)));

export class Butai {
  constructor(readonly exe: string) {}

  run(args: string[]): Promise<string> {
    return new Promise((resolve, reject) => {
      // From home, because a daemon this starts stays where it was started: its
      // first project is that folder, and Windows will not replace a folder some
      // process is standing in, which here would be the app's own.
      execFile(this.exe, args, { env, cwd: homedir(), windowsHide: true, maxBuffer: 1 << 24 }, (error, stdout, stderr) => {
        if (error) reject(new Error(stderr.trim().replace(/^Error: /, "") || error.message));
        else resolve(stdout);
      });
    });
  }

  async json<T>(args: string[]): Promise<T> {
    return JSON.parse(await this.run(["--json", ...args])) as T;
  }
}

/** The steps to show, for somebody standing at the other computer. */
export function steps(invite: Invite): string {
  const minutes = Math.round(invite.expires_in / 60);
  return [
    `1.  On the other computer, open a terminal and run:`,
    `        ${invite.command}`,
    ``,
    `2.  It shows a fingerprint. Answer yes if it is:`,
    `        ${invite.fingerprint}`,
    ``,
    `3.  Type this code as the password:`,
    `        ${invite.code}`,
    ``,
    `4.  In butai there, press Alt+H and type:`,
    `        ${invite.destination}`,
    ...invite.other_destinations.flatMap((d) => [``, `On the same network, ${d} works too.`]),
    ``,
    `The code works once, for ${minutes} minutes.`,
    ``,
    `To type ${invite.name} instead of the address, use "Copy SSH config" and`,
    `add what it copies to ~/.ssh/config on the other computer.`,
  ].join("\n");
}
