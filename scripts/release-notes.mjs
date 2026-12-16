import { writeFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

export function releaseNotesPreamble(channel, version) {
  if (channel === 'alpha') return '';
  if (channel !== 'beta') {
    throw new Error(`Unsupported release channel ${channel}; expected alpha or beta`);
  }
  const displayVersion = version ? ` (${version})` : '';
  return [
    `## Install and upgrade paths${displayVersion}`,
    '',
    '- **New users:** Install the Rust beta with `npm install -g dimcode@beta` and launch `dim` or `dimcode` (uses `~/.dimcode`). `dimcode@latest` remains on the legacy v2 TypeScript CLI (`0.5.38`) until stable.',
    '- **Legacy v2 users:** Upgrade with `npm install -g dimcode@beta`. On first start, beta prints a one-time notice when it detects a legacy database file under `~/.dimcode/v2` or `~/.dim/v2` and leaves legacy data untouched so you can postpone importing indefinitely. When ready, close the legacy CLI and Desktop and run `dimcode migration` (`dimcode migration list` for progress, `dimcode migration retry TASK` to resume). If an existing native v3 store needs an offline rewrite, interactive startup asks before rewriting (`Ctrl+C` leaves the store unchanged); non-interactive callers should run `dimcode daemon migrate`.',
    '- **Alpha users (`dimcode-alpha` / `dima`):** `~/.dimcode-alpha` and `~/.dimcode` stay isolated by design. `dima` continues upgrading within the alpha channel and does not automatically switch to beta or move alpha sessions and account files.',
    '',
  ].join('\n');
}

function main(argv) {
  let channel = '';
  let version = '';
  let output = '';
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--channel') {
      channel = argv[++i] ?? '';
    } else if (arg === '--version') {
      version = argv[++i] ?? '';
    } else if (arg === '--output') {
      output = argv[++i] ?? '';
    } else {
      throw new Error(`Unknown argument: ${arg}`);
    }
  }
  if (!channel) {
    throw new Error('Missing required --channel argument');
  }
  const content = releaseNotesPreamble(channel, version);
  if (output) {
    writeFileSync(output, content);
  } else if (content) {
    process.stdout.write(content);
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main(process.argv.slice(2));
}
