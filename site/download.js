void (async () => {
  const button = document.querySelector('.actions a.primary');
  const releases = button.href;
  const hints = navigator.userAgentData;
  const platform = hints?.platform || navigator.platform;
  const mobile =
    hints?.mobile ||
    /Android|iPhone|iPad|CrOS/.test(navigator.userAgent) ||
    (platform === 'MacIntel' && navigator.maxTouchPoints > 1);
  const os = mobile
    ? null
    : /^Win/i.test(platform)
      ? 'Windows'
      : /^Mac/i.test(platform)
        ? 'macOS'
        : /^Linux/i.test(platform)
          ? 'Linux'
          : null;

  async function architecture() {
    try {
      const info = await hints?.getHighEntropyValues(['architecture', 'bitness']);
      if (info?.bitness === '32') return 'unsupported';
      if (info?.bitness === '64' && info.architecture === 'arm') return 'arm64';
      if (info?.bitness === '64' && info.architecture === 'x86') return 'x64';
    } catch {
      // Client hints may be blocked by browser permissions.
    }
    // MacIntel is also reported on Apple Silicon.
    if (/arm64|aarch64/i.test(platform + navigator.userAgent)) return 'arm64';
    if (os !== 'macOS' && /x86_64|Win64|amd64|x64/i.test(platform + navigator.userAgent))
      return 'x64';
    return null;
  }

  try {
    const [response, cpu] = await Promise.all([
      fetch('https://api.github.com/repos' + new URL(releases).pathname),
      architecture(),
    ]);
    if (!response.ok) return;
    const { assets } = await response.json();
    const options = [];
    for (const [system, extension] of [
      ['macOS', '.dmg'],
      ['Windows', '.exe'],
      ['Linux', '.AppImage'],
    ]) {
      for (const arch of ['arm64', 'x64']) {
        const pattern =
          arch === 'arm64' ? /[-_](arm64|aarch64)[.-]/i : /[-_](x64|amd64|x86_64)[.-]/i;
        const asset = assets.find(({ name }) => name.endsWith(extension) && pattern.test(name));
        if (!asset) continue;
        const chip = system === 'macOS' ? (arch === 'arm64' ? 'Apple Silicon' : 'Intel') : arch;
        options.push({
          system,
          arch,
          label: system + ' · ' + chip,
          url: asset.browser_download_url,
        });
      }
    }
    if (!options.length) return;

    const dialog = document.createElement('dialog');
    dialog.className = 'downloads';
    dialog.setAttribute('aria-label', 'Download options');
    dialog.innerHTML =
      '<form method="dialog"><button>Close</button></form><strong>Choose your platform</strong>';
    for (const option of [...options, { label: 'All files on GitHub ↗', url: releases }]) {
      const link = document.createElement('a');
      link.href = option.url;
      link.textContent = option.label;
      dialog.append(link);
    }
    document.body.append(dialog);

    const match = options.find((item) => item.system === os && item.arch === cpu);
    const label = button.lastChild;
    const chooser = match ? document.createElement('a') : button;
    if (match) {
      button.href = match.url;
      label.textContent = 'Download for ' + os;
      button.title = match.label;
      chooser.href = releases;
      chooser.className = 'platforms';
      chooser.textContent = 'Other platforms';
      button.parentElement.append(chooser);
    } else {
      label.textContent = os && !cpu ? 'Download for ' + os : 'Choose platform';
    }
    chooser.setAttribute('aria-haspopup', 'dialog');
    chooser.addEventListener('click', (event) => {
      if (!dialog.showModal || event.metaKey || event.ctrlKey) return;
      event.preventDefault();
      dialog.showModal();
    });
  } catch {
    // Keep the original release link when GitHub is unavailable.
  }
})();
