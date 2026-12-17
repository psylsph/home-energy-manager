# Installation Guide

How to install, update, and run Home Energy Manager on different platforms. For advanced setups (headless server, Docker, unRAID, multi-instance), see the relevant section below.

---

## Using the App on Your Phone

Don't want to be stuck at your computer to check on your solar? You can open the app on your phone too. It's a web page, so there's nothing extra to install on the phone — just point your phone's browser at it and you're done. This section assumes you're running the app on a Windows PC that's left turned on (not in headless/server mode).

### What you'll need

- A Windows PC running Home Energy Manager, **left turned on**
- Your phone connected to the **same Wi-Fi network** as that PC (e.g. both on `home-wifi`, not one on Wi-Fi and one on mobile data)
- The **IP address** of the PC (we'll show you how to find this in Step 2)

### Step 1: Install the app on your PC

> **Windows security notice:** Windows SmartScreen may warn that the app is from an unknown publisher because it is not code-signed. The installer is scanned clean by VirusTotal. If your antivirus flags it as malware, please report a security vulnerability at <https://github.com/psylsph/home-energy-manager/issues>. If your antivirus flags the app, see [Bypassing the SmartScreen warning](#bypassing-the-smartscreen-warning) below.

1. On your PC, open a web browser and go to the [**Releases page**](https://github.com/psylsph/home-energy-manager/releases/latest)
2. Download the `.msi` file (pick the latest one at the top)
3. Once it finishes downloading, double-click it to run the installer
4. Follow the prompts — the app installs like any other Windows program
5. Launch **Home Energy Manager** from your **Start menu**

You'll see a window pop up showing your inverter data. Leave it open — the phone will be talking to this window in a moment.

> 💡 **Tip:** If you want the app to start automatically when Windows boots, open it once, go to **Settings → App → Start on Login** and turn the toggle on. That way the app's always running, even after a restart. (You can also still manage this from the OS-level **Start → Settings → Apps → Startup** panel — the app reads back whatever is registered there.)

### Step 2: Find your PC's IP address

This is the little number that identifies your computer on your home network. It looks something like `192.168.1.42` or `10.0.0.25`.

**On Windows:**

1. Press the **Windows key + R** to open the Run box
2. Type `cmd` and press **Enter** to open a black command-prompt window
3. Type `ipconfig` and press **Enter**
4. Look for the line that says **IPv4 Address** under your Wi-Fi or Ethernet adapter — that's your number. It'll look like `192.168.1.42`.

> 💡 **Write this number down** — you'll need it in a moment. In the examples below we'll pretend yours is `192.168.1.42`. Replace it with your actual one.

### Step 3: Open it on your phone

1. On your phone, open your web browser (Safari on iPhone, Chrome on Android — any browser works)
2. In the address bar at the top, type: `http://192.168.1.42:7337`
   - Replace `192.168.1.42` with the number you wrote down in Step 2
   - The `:7337` part is the **port** — always include it, with the colon in front
3. Press **Go** or the enter key on your keyboard

You should see the Home Energy Manager dashboard appear, just like on your computer. 🎉

### Step 4: Add it to your home screen (optional, but nice)

This puts a little app-style icon on your phone so you can open it like a regular app:

**On iPhone (Safari):**

1. Tap the **Share button** (the square with the arrow pointing up)
2. Scroll down and tap **Add to Home Screen**
3. Give it a name like "Energy" and tap **Add**

**On Android (Chrome):**

1. Tap the **three dots** (⋮) in the top-right corner
2. Tap **Add to Home screen** or **Install app**
3. Give it a name like "Energy" and tap **Add**

Now you can open it with one tap, just like a normal app.

### Glance from your Apple Watch (or any tiny screen)

There's a built-in mini display page that shows just the live numbers — solar, battery, grid, home — sized for a small screen. It's the fastest way to check your system from a phone or an Apple Watch without loading the full dashboard.

**At home on Wi-Fi (the easy option):**

1. Find your PC's IP address from Step 2 above (e.g. `192.168.1.42`)
2. On your phone or watch browser, open: `http://192.168.1.42:7337/mini`
   - Keep the `:7337` and the `/mini` on the end
3. That's it. The page refreshes itself every 10 seconds. Bookmark it or add it to your home screen / watch app grid for one-tap access.

The mini page shows: solar generation, home consumption, battery state of charge and charge/discharge power, and whether you're importing from or exporting to the grid. A red outline appears if the inverter has tripped, the grid is down, or the battery is over temperature.

**Away from home (over Tailscale):**

The Apple Watch itself can't run Tailscale, but your iPhone can — and the watch asks the iPhone to open the URL, so the iPhone is the bridge. You'll need Tailscale set up on the PC running Home Energy Manager and on the iPhone; once both are on the same tailnet, the same `/mini` URL works from anywhere with end-to-end encryption (no port forwarding, no cloud).

1. On the PC, install Tailscale and join your tailnet:

   ```bash
   curl -fsSL https://tailscale.com/install.sh | sh
   sudo tailscale up
   # Note the Tailscale IP it prints (e.g. 100.x.y.z), or get it later with:
   tailscale ip -4
   ```

2. On the iPhone, install **Tailscale** from the App Store, sign in to the same account, and make sure the toggle is on
3. On either device, open `http://<tailscale-ip>:7337/mini` in Safari — e.g. `http://100.64.1.2:7337/mini`
4. Bookmark it on the iPhone, then in the Watch app on the iPhone add the bookmark to the watch's Safari (or just type the URL on the watch)
5. The iPhone needs to be on and connected to Tailscale for the watch to fetch a fresh reading. If the iPhone is on home Wi-Fi, the plain LAN IP also works — use whichever is closer

This is exactly the same setup as the main README's **"📱 Using on Your Phone Away From Home"** section, just with `/mini` on the end of the URL. For an `https://` address instead of the IP and port, see [HTTPS over Tailscale](#https-over-tailscale).

<details>
<summary><b>Power-user option: build a custom Shortcut from the raw JSON</b></summary>

Prefer to format the readout yourself (different fields, your own wording, a complication that runs without opening a browser)? There's a matching JSON endpoint at `/api/mini/status` that returns a compact, flat object:

```json
{ "ok": true, "solar_kw": 4.2, "battery_kw": -1.8, "grid_kw": 0.9,
  "home_kw": 1.5, "soc": 64, "battery_state": "discharging",
  "battery_mode": "eco", "conn": "connected", "age_s": 4,
  "device": "Gen3 Hybrid", "fault": false }
```

Sign convention: `battery_kw` is positive when discharging, negative when charging; `grid_kw` is positive when importing, negative when exporting.

To show this on an Apple Watch:

1. On your iPhone, open the **Shortcuts** app and create a new shortcut
2. Add **Get Contents of URL** → `http://192.168.1.42:7337/api/mini/status`
3. Add a **Text** action and build a line from the dictionary fields (e.g. `☀ {solar_kw} kW · 🔋 {soc}%`)
4. Add **Show Result**
5. In the shortcut's settings (**( i )**), turn on **Show in Watch** and set **Run on iPhone**

Because the iPhone does the fetching (not the watch), this works on a GPS-only watch. The iPhone needs to be on and able to reach the PC — same Wi-Fi at home, or Tailscale on the go. To make the same Shortcut work from anywhere, install Tailscale on the PC and on the iPhone (see the **"Away from home (over Tailscale)"** section above), then swap the LAN IP in the Shortcut's URL for the PC's Tailscale IP.

</details>

### It doesn't work — what now?

**Phone says "can't connect" or "site not found":**

- Double-check you're on the **same Wi-Fi network** as the PC running the app (not on mobile data, not on a guest network, not on a 5GHz vs 2.4GHz split if your router separates them — most modern routers don't, but some do)
- Double-check the IP address. If your PC goes to sleep, or you restart your router, the number can change. Just run through Step 2 again to get the new one.
  - To stop the number changing, open **Settings → Network & Internet → Wi-Fi → your network → IP assignment → Edit**, and switch from **Automatic (DHCP)** to **Manual**. Turn on IPv4 and fill in the same IP address as before. That locks it in.
- Make sure the Home Energy Manager window is still open on your PC (it has to be running for the phone to reach it)
- A firewall can block the connection. On Windows, antivirus programs (Norton, McAfee, even Windows Defender Firewall) are the usual culprits — try temporarily disabling your firewall to see if that's it. On Linux, if you've enabled `ufw` you'll need to open the port with `sudo ufw allow 7337` (or `sudo firewall-cmd --add-port=7337/tcp --permanent && sudo firewall-cmd --reload` on Fedora/openSUSE).

**Phone says "this site is not secure" or shows a warning:**

- That's normal and expected. The app talks to your inverter over your local network, so it uses plain `http://` (no `s`). Your data never leaves your house — it's only your phone talking to your PC. You can safely tap "Proceed" or "Visit this website". If you'd rather have a proper `https://` address, see [HTTPS over Tailscale](#https-over-tailscale).

**It works at home but not when I'm out:**

- That's expected! When you're out and about, your phone isn't on your home Wi-Fi anymore, so it can't reach the PC. The safe way to use it away from home is Tailscale, a free private network between your own devices: see [HTTPS over Tailscale](#https-over-tailscale), which also gives you an `https://` address.

**Tip for an always-reliable setup:** Set your PC to **never sleep** while plugged in (**Settings → System → Power → Screen and sleep → When plugged in, PC goes to sleep after → Never**) and turn on the **Startup** toggle for the app (see Step 1). That way the dashboard is always reachable from your phone whenever you're home. For a truly hands-off setup that runs 24/7 without your PC being on, see the [Raspberry Pi (headless server)](#raspberry-pi-headless-server) section below.

---

## Quick Install

### Windows

> **Windows security notice:** Windows SmartScreen may warn that the app is from an unknown publisher because it is not code-signed. The installer is scanned clean by VirusTotal. If your antivirus flags it as malware, please report a security vulnerability at <https://github.com/psylsph/home-energy-manager/issues>.

1. Download the `.msi` file from the [**Releases page**](https://github.com/psylsph/home-energy-manager/releases/latest)
2. Double-click it to run the installer
3. Follow the prompts — the app installs like any other Windows program
4. Launch **Home Energy Manager** from your Start menu

#### "Windows protected your PC" — how to bypass the SmartScreen warning

<a id="bypassing-the-smartscreen-warning"></a>

The first time you run the installer (or the app itself), Windows may pop up a blue full-screen message saying **"Windows protected your PC"** and refuse to open the file. That's Microsoft Defender SmartScreen being cautious because the app isn't code-signed by a known publisher. It doesn't mean the app is dangerous — it just means Microsoft doesn't recognise the developer yet. The installer has been scanned by VirusTotal and comes back clean.

**If you see the blue "Windows protected your PC" screen:**

1. **Don't click "Don't run"** — but don't panic either. Just look at the message for a moment.
2. The **"More info"** link is small and grey, just below the main warning text. **Click that.**
3. A new line will appear at the bottom: **"Run anyway"**. **Click that.**
4. Windows will ask once more if you're sure. Click **Yes** (or **Run**).
5. The installer (or app) will now open normally. You only have to do this once per machine — after that, Windows remembers your choice.

**If Edge keeps flagging the download as "suspicious" or "uncommon":**

When you click the `.msi` link in Microsoft Edge, it may show a banner at the top of the downloads panel saying something like *"This file is not commonly downloaded and could be unsafe."* Or the download might just refuse to start. That's Edge being extra cautious.

1. Click the **three dots (⋯)** next to the warning in the downloads panel
2. Choose **"Keep"** or **"Download anyway"**
3. Edge will save the file. Once saved, follow the blue-screen steps above to actually run it.

**If your antivirus (Norton, McAfee, Bitdefender, Kaspersky, etc.) deletes or quarantines the installer:**

This is the same root cause — the app isn't code-signed, so some security suites get jumpy.

1. Open your antivirus program
2. Find the **quarantine** or **threat history** section
3. Look for an entry named **"givenergy-local"** or **"home-energy-manager"**
4. Choose **"Restore"** or **"Allow"** (the exact wording depends on your antivirus)
5. Add the folder you downloaded the file to (usually `Downloads`) to the antivirus's **exclusions / allowlist** so it doesn't get flagged again
6. Now follow the blue-screen steps above to run it

**If you're still stuck:** see the [FAQ](./FAQ.md) for more help, or open an issue at <https://github.com/psylsph/home-energy-manager/issues> and someone will walk you through it.

### macOS

The macOS app is built for **Apple Silicon** (M1 and later) only. On an Intel
Mac, see [Intel Macs](#intel-macs) below.

1. Download the file starting `macOS-Apple-Silicon-` from the [**Releases page**](https://github.com/psylsph/home-energy-manager/releases/latest)
2. Open the `.dmg` and drag the app to your **Desktop**, not `/Applications`:
   the app is only ad-hoc signed, and macOS 26.5 and later block that from
   `/Applications`
3. On first launch, either:
   - **Double-click `Launch.command`** inside the DMG window (auto-handles Gatekeeper), **or**
   - **Right-click** the app on your Desktop → **Open** → **Open**
4. After the first launch, you can open it normally by double-clicking it

> **If the app loads but hangs / becomes unresponsive:** This is usually a macOS quarantine flag issue. Run this in Terminal and try again:
>
> ```bash
> xattr -d com.apple.quarantine ~/Desktop/Home\ Energy\ Manager.app
> ```
>
> If it still hangs, open **Console.app**, search for `Home Energy` in the crash logs, and [open an issue](https://github.com/psylsph/home-energy-manager/issues/new) with what you find.

#### Intel Macs

Home Energy Manager no longer ships a macOS download for Intel Macs. GitHub's
Intel Mac build machines kept failing to turn up, so some releases went out
without one, and Apple has stopped making Intel Macs. Releases up to
**v1.34.0** still have their Intel download. If you have an Intel Mac, pick one
of these, in order of preference:

1. **Run it in Docker (recommended).** The Docker image runs natively on an
   Intel Mac and gets every release. See [Docker on a Mac](#docker-on-a-mac).
2. **Put Linux on the Mac.** An Intel Mac too old for current macOS makes a good
   always-on box for HEM. See [Linux on an old Mac](#linux-on-an-old-mac).
3. **Stay on v1.34.0.** Download `macOS-Intel-Home-Energy-Manager-v1.34.0.dmg`
   from the [v1.34.0 release](https://github.com/psylsph/home-energy-manager/releases/tag/v1.34.0).
   It won't get fixes or new features. Don't install it over settings and
   history written by a newer version: an older version may not read what a
   newer one saved, so copy `~/.givenergy-local/` somewhere safe first.
4. **Build it yourself.** See [Building on macOS](#building-on-macos). You'll
   need to rebuild for each new version, because the update banner can't
   point you at an Intel download.

### Linux on an old Mac

Installing Debian, Ubuntu or Linux Mint on an old Intel Mac lets it run the
normal x86_64 `.deb`, the [headless install](#running-headless-as-a-background-service)
or [Docker](#option-2-docker), all fully supported.

- **Back up `~/.givenergy-local/` before wiping macOS.** Copy it to a USB stick
  or another computer; the steps in [Copying Settings to Another PC](#copying-settings-to-another-pc)
  bring it across.
- **Use a wired network connection if you can.** Some older Macs' Broadcom
  Wi-Fi needs extra driver packages before it works.
- **Macs with a T2 chip** (most 2018–2020 models) need the
  [t2linux](https://t2linux.org) project's kernel for the keyboard, trackpad and
  Wi-Fi to work. Older Macs generally install as they are.
- To use it as a server you reach from a browser, follow
  [Running Headless](#running-headless-as-a-background-service). The
  [Raspberry Pi](#raspberry-pi-headless-server) steps show how to run it as a
  service; on a Mac use the `amd64` `.deb` instead of `arm64`, and your own user
  name where they say `pi`.

### Linux

**Ubuntu / Debian / Raspberry Pi OS:**

1. Download the `.deb` file from the [**Releases page**](https://github.com/psylsph/home-energy-manager/releases/latest)
   - Most computers: the file with `amd64` in the name
   - Raspberry Pi (64-bit OS only): the file with `arm64` in the name
2. Install it:

   ```bash
   sudo apt install ./home-energy-manager_*_amd64.deb
   ```

3. Launch from your app menu, or run `givenergy-local` in a terminal

**Fedora / openSUSE:**

1. Download the `.rpm` file from the [**Releases page**](https://github.com/psylsph/home-energy-manager/releases/latest)
2. Install it:

   ```bash
   sudo dnf install ./home-energy-manager-*.rpm    # Fedora
   sudo zypper install ./home-energy-manager-*.rpm  # openSUSE
   ```

> **Accessing the app from another device?** The web UI listens on port
> **7337**. If you'll be opening it from your phone, another computer, or
> anywhere other than the machine it's running on, you need to let that port
> through your firewall — otherwise the page simply won't load:
>
> - **Ubuntu / Debian** (using `ufw`): `sudo ufw allow 7337`
> - **Fedora / openSUSE** (using `firewalld`): `sudo firewall-cmd --add-port=7337/tcp --permanent && sudo firewall-cmd --reload`
>
> You can skip this if you're only using the app on the same machine it's
> installed on — it's only needed for remote access.

#### Linux system requirements

On some Linux distributions you may need to install two system libraries first:

```bash
sudo apt install libwebkit2gtk-4.1-0 librsvg2-2
```

Recent `.deb` packages install these automatically, but older builds don't — if the app fails to launch, try running this command.

> **Raspberry Pi** users: you need a **64-bit operating system** (Raspberry Pi OS 64-bit, Ubuntu Server 64-bit, etc.). The 32-bit OS is not supported.

#### Linux source-build dependencies

Building a desktop bundle from source on Debian, Ubuntu, or LMDE requires the
same development packages used by the project's Linux CI builds:

```bash
sudo apt install \
  libwebkit2gtk-4.1-dev \
  librsvg2-dev \
  libssl-dev \
  libgtk-3-dev \
  libayatana-appindicator3-dev
```

Install `rpm` as well if you are creating an RPM bundle:

```bash
sudo apt install rpm
```

Development packages matter even when the equivalent runtime libraries are
already installed. Tauri and its AppImage tooling use pkg-config metadata such
as `ayatana-appindicator3-0.1.pc` and `librsvg-2.0.pc` while bundling. Without
it, `cargo tauri build` may compile the application and then fail with either
`Can't detect any appindicator library` or a `linuxdeploy` GTK plugin error.
Home Energy Manager needs the appindicator package specifically because its
minimise-to-tray support enables Tauri's `tray-icon` feature.

### Updating

To update, simply download and install the latest version from the [**Releases page**](https://github.com/psylsph/home-energy-manager/releases/latest) — your settings and history are preserved automatically.

On a headless Debian or Raspberry Pi OS install there is also a one-command updater, `givenergy-local-update`, which can run itself on a weekly timer — see [Raspberry Pi (headless server)](#raspberry-pi-headless-server).

### Uninstalling

**Linux (`.deb`):**

```bash
sudo apt purge home-energy-manager
```

This removes the app but keeps your data. To delete your settings and history as well:

```bash
rm -rf ~/.givenergy-local
```

⚠️ **This permanently deletes all your recorded energy history and settings.**

**Windows:** Use **Settings → Apps → Installed apps** to uninstall.

**macOS:** Drag the app to the Bin.

---

## Running Headless (as a Background Service)

You can run Home Energy Manager without a desktop window — it serves the full web UI to any browser on your network. This is ideal for a Raspberry Pi or always-on server. To reach it over HTTPS, from home or away, see [HTTPS over Tailscale](#https-over-tailscale).

### Option 1: Native

Build from source and run in the background. The most common gotcha here is
that a bare `cargo build --release` does **not** embed the frontend — you end
up with a binary that has no UI to serve. The fix is to either build a proper
package (the `.deb` / `.rpm` route above) or, if you just want a standalone
binary, build it with `cargo tauri build --no-bundle` and then deploy the
`dist/` folder alongside the binary.

**Recommended: build a self-contained bundle for your distro**

```bash
# 1. Install build dependencies
npm install
cargo install tauri-cli

# 2. Build the frontend
npm run build

# 3. Build a native package (creates .deb on Debian/Ubuntu, .rpm on Fedora/RHEL)
cargo tauri build --bundles deb,rpm
```

The resulting `.deb` / `.rpm` is in `src-tauri/target/release/bundle/`. Install
it the normal way for your distro and `givenergy-local` will be on your `PATH`
with the web UI bundled at the right system path — no further setup needed.

**Alternative: hand-deployed binary + dist/**

If you just want a single binary to copy to a server, use Tauri's no-bundle
build and keep `dist/` next to the binary:

```bash
# 1. Build dependencies
npm install
cargo install tauri-cli

# 2. Build the frontend
npm run build

# 3. Build the binary (no installer; dist/ stays where it is)
cargo tauri build --no-bundle

# 4. Deploy the binary AND the dist/ folder together
sudo mkdir -p /opt/givenergy-local
sudo cp src-tauri/target/release/givenergy-local /opt/givenergy-local/
sudo cp -r dist /opt/givenergy-local/

# 5. Run headless
nohup /opt/givenergy-local/givenergy-local --headless \
  > /var/log/givenergy-local.log 2>&1 &
```

The binary searches for `dist/` next to itself first, so this layout just
works. If you ever need to put `dist/` somewhere else, point at it with
`--dist /path/to/dist`.

> If you ever see the binary start in "API-only mode" (no web UI), check the
> log for "No frontend dist directory found" — it lists every path it searched
> and how to fix the layout.

#### Proxmox VE LXC

The repository includes a first-party helper that creates a dedicated,
unprivileged Debian 13 LXC and installs the latest Home Energy Manager release
without Docker. Run it as `root` on the Proxmox host, not inside an existing
container.

Download and inspect the helper before running it:

```bash
curl --fail --silent --show-error --location \
  --output /tmp/home-energy-manager-lxc.sh \
  https://raw.githubusercontent.com/psylsph/home-energy-manager/master/scripts/proxmox/create-lxc.sh
less /tmp/home-energy-manager-lxc.sh
bash /tmp/home-energy-manager-lxc.sh
```

The defaults are an unprivileged container with one CPU core, 1 GB RAM, 512 MB
swap, a 4 GB root disk, DHCP on `vmbr0`, autostart enabled, and the web UI on
port 7337. The helper automatically chooses active template and root-disk
storage, downloads a Debian 13 template, verifies that the in-container installer
matches the copy reviewed with the helper, installs the architecture-matched
release `.deb`, verifies its GitHub SHA-256 digest, and checks the local API.

Common overrides are environment variables:

```bash
HEM_CTID=250 \
HEM_BRIDGE=vmbr1 \
HEM_ROOTFS_STORAGE=local-lvm \
HEM_MEMORY_MB=2048 \
bash /tmp/home-energy-manager-lxc.sh
```

For a static IPv4 address, include its prefix and gateway:

```bash
HEM_IP_CONFIG=192.168.1.50/24 \
HEM_GATEWAY=192.168.1.1 \
bash /tmp/home-energy-manager-lxc.sh
```

Other available overrides are `HEM_HOSTNAME`, `HEM_CORES`, `HEM_SWAP_MB`,
`HEM_DISK_GB`, `HEM_PORT`, and `HEM_TEMPLATE_STORAGE`.

The helper prints the container ID and dashboard URL when installation
finishes. To update later, run the installed update command through Proxmox:

```bash
pct exec <container-id> -- update
```

Updates stop the service, save a pre-update copy of the persistent data under
`/var/backups/home-energy-manager/`, retain the three newest backups, verify the
new package digest, install it, restart the service, and check `/api/status`.
The update command itself is refreshed automatically by each package update,
so updater improvements (like download retries) reach existing containers
without reinstalling the app. Before changing anything, the updater also
downloads and verifies the currently installed package. Both downloads are
retried a few times so a download that fails while GitHub is still publishing
the release (a transient 404) doesn't abort the update. If package
installation or the post-update health check fails, it reinstalls that package
and restores the pre-update data automatically.
Settings, logs, and history live under `/var/lib/givenergy-local` and are not
owned by the application package.

The Home Energy Manager web interface and control API do not provide their own
login screen. Put the LXC only on a trusted LAN or restrict access to port 7337
with the Proxmox firewall. The container must be able to reach the inverter or
data adapter on TCP port 8899 and GitHub over HTTPS for installation and
updates. To reach the dashboard over HTTPS, see
[HTTPS over Tailscale](#https-over-tailscale), which covers the container's
TUN device.

To remove the complete installation, first confirm the printed container ID,
then stop and destroy that LXC using the normal Proxmox UI or `pct`. Destroying
the LXC also permanently deletes its settings and history unless you back up
`/var/lib/givenergy-local` first.

#### Raspberry Pi (headless server)

Home Energy Manager runs great on a Raspberry Pi as a dedicated home server. You need **64-bit** Trixie (Debian 13) or newer — older releases (Bookworm, Raspberry Pi OS) ship glibc 2.36 which is too old for the prebuilt binary.

**1. Install the ARM64 `.deb`**

Download the latest `arm64.deb` from the [Releases page](https://github.com/psylsph/home-energy-manager/releases/latest) and install:

```bash
sudo dpkg -i home-energy-manager_*_arm64.deb
```

This installs `givenergy-local` to `/usr/bin/` — it's now on your PATH.

**2. Run headless**

```bash
givenergy-local --headless
```

The web UI is available at `http://<pi-ip>:7337` from any browser on your network. If it won't load from another device, check your firewall — Raspberry Pi OS doesn't enable one by default, but if you've set up `ufw`, allow the port with `sudo ufw allow 7337`.

**3. Auto-start on boot (systemd)**

Create a systemd service so the app starts automatically when the Pi boots:

```bash
sudo tee /etc/systemd/system/givenergy-local.service << 'EOF'
[Unit]
Description=Home Energy Manager
After=network.target

[Service]
Type=simple
ExecStart=/usr/bin/givenergy-local --headless
Restart=on-failure
RestartSec=5
User=pi

[Install]
WantedBy=multi-user.target
EOF

sudo systemctl daemon-reload
sudo systemctl enable --now givenergy-local
```

Check it's running:

```bash
sudo journalctl -u givenergy-local -f
```

**4. Keep it updated (optional)**

The package ships a `givenergy-local-update` command that does the whole update
in one go: it looks up the latest release, downloads the right `.deb`, checks
the SHA-256 digest published with it, stops the service, installs, and starts it
again. If the new version does not answer on its port within a few seconds, it
puts the previous package back and starts that instead.

```bash
sudo givenergy-local-update            # update now
sudo givenergy-local-update --check    # report only; exit code 10 means one is available
```

Your settings and history are not part of the package and are never replaced by
an update. A copy of `~/.givenergy-local` is still taken to
`/var/backups/givenergy-local` before each update (the newest three are kept),
so you can go back by hand if you ever need to.

To let the Pi update itself, enable the weekly timer that comes with the
package — nothing turns it on for you:

```bash
sudo systemctl enable --now givenergy-local-update.timer
```

It runs once a week, with up to a few hours of random delay so every HEM does not
reach GitHub at the same moment, and catches up on a run that was missed while
the Pi was off. Check on it with:

```bash
systemctl list-timers givenergy-local-update.timer
sudo journalctl -u givenergy-local-update.service
```

Leave the timer disabled if you would rather decide for yourself: the dashboard
still tells you when a newer release exists, and the command is always there.

If your unit is called something else, or it runs on a port other than the one
in its `ExecStart`, say so: `sudo givenergy-local-update --service my-hem.service
--port 8080`.

**5. Access the Pi securely from your phone with Tailscale (optional)**

Tailscale lets you reach the HEM web interface when your phone is away from
home without opening port 7337 to the public internet. The Pi remains the one
always-on HEM instance; the Android or iPhone only runs the Tailscale app and a
web browser. Do **not** install or run a second headless HEM instance on the
phone.

```text
                         Tailscale tailnet
              encrypted private connection over the internet

  Android phone                                     Raspberry Pi
  Tailscale app + Chrome                            Tailscale + HEM
  http://100.x.y.z:7337  ----------------------->  :7337
                                                     |
                                                     | LAN / TCP 8899
                                                     v
                                                GivEnergy inverter
```

On the Pi, install Tailscale and join the same tailnet as your phone:

```bash
curl -fsSL https://tailscale.com/install.sh | sh
sudo tailscale up
# Note the address printed, or display it later with:
tailscale ip -4
```

On Android:

1. Install **Tailscale** from the [Google Play Store](https://play.google.com/store/apps/details?id=com.tailscale.ipn).
2. Sign in using the same Tailscale account as the Pi and switch Tailscale on.
3. Open Chrome and visit `http://<pi-tailscale-ip>:7337`, replacing the placeholder with the Pi address (usually in the `100.x.y.z` range).
4. Optionally choose **⋮ → Add to Home screen** or **Install app**.

On iPhone, install Tailscale from the [App Store](https://apps.apple.com/app/tailscale/id1470499037), sign in to the same account, switch it on, and open the same URL in Safari.

A few important points:

- Use the **Pi's Tailscale IP**, not the inverter's LAN address. The phone does not need direct access to the inverter.
- The Pi must stay powered on and HEM must be running. Tailscale only provides the network path; it does not replace HEM.
- Tailscale uses Android/iOS's VPN slot. If another VPN is active, disable it or check its routing if the connection does not work.
- You do not need port forwarding, Tailscale Funnel, or a subnet router for this setup.
- For an `https://` address instead of `http://100.x.y.z:7337`, see [HTTPS over Tailscale](#https-over-tailscale).
- If the URL does not open, first confirm that Tailscale shows both devices as connected, then try the Pi's Tailscale IP from the Pi itself with `curl http://127.0.0.1:7337/api/status`.

#### Blank window, flicker, or the app fails to open on Raspberry Pi

On Raspberry Pi GPU stacks (notably the Pi 5's VideoCore VII, and Pi 4 with the default Raspberry Pi OS desktop) WebKitGTK's DMA-BUF GPU renderer can fail to produce a first paint, show banded / torn output, or stop the window from opening at all. This is the same family of bugs tracked upstream at [tauri-apps/tauri#13885](https://github.com/tauri-apps/tauri/issues/13885) and [launchpad.net/bugs/2037015](https://bugs.launchpad.net/bugs/2037015).

The fix is to force WebKitGTK to its legacy software path by setting two environment variables **before** the `givenergy-local` process starts — Tauri's setup hook runs too late.

Recent versions do this automatically: on launch the app checks the board model (`/proc/device-tree/model`) and, on Raspberry Pi hardware, falls back to software rendering by itself (issue #298). No wrapper or extra configuration is needed. If you specifically want the accelerated renderer back — for example to test whether a newer Pi OS image has fixed the underlying WebKitGTK bugs — set:

```bash
GIVENERGY_LOCAL_ALLOW_GPU_RENDERER=1 givenergy-local
```

For older versions, or to control the environment manually, a small wrapper script in `scripts/run-with-software-renderer.sh` sets the same variables and forwards any flags you give it (`--headless`, `--port 8080`, etc.) to the real binary. Fetch and install it once:

```bash
sudo install -m 0755 \
  <(curl -fsSL https://raw.githubusercontent.com/psylsph/home-energy-manager/master/scripts/run-with-software-renderer.sh) \
  /usr/local/bin/givenergy-local-safe
```

Then launch the GUI through it instead of the bare binary (on a current version this is only needed to override the automatic detection):

```bash
givenergy-local-safe                  # opens the app window
givenergy-local-safe --headless       # runs as a headless server (drop into systemd)
```

Override either environment variable per-launch if you need to — anything you set in your shell is left alone:

```bash
WEBKIT_DISABLE_DMABUF_RENDERER=0 givenergy-local-safe
```

If the wrapper doesn't help, the underlying issue is the WebKitGTK GPU path on that specific Pi OS image and the workaround is to run headless: `givenergy-local --headless`, then open the dashboard from any other device on your network at `http://<pi-ip>:7337`. The systemd unit above works as-is if you point `ExecStart` at `givenergy-local-safe` instead of `givenergy-local`.

### Option 2: Docker

The easiest way to run Home Energy Manager in Docker is to use the prebuilt Docker Hub image:

```bash
docker pull psylsph/home-energy-manager:latest
```

Then start it:

```bash
docker run -d --name givenergy-local --restart unless-stopped -p 7337:7337 -v home-energy-manager-data:/root/.givenergy-local psylsph/home-energy-manager:latest
```

Open `http://localhost:7337` on the Docker host, or `http://<server-ip>:7337` from another device on your network. For an HTTPS address, put Tailscale on the Docker host as in [HTTPS over Tailscale](#https-over-tailscale); the container doesn't change.

> **Note:** The container is named `givenergy-local` to match the Compose and unRAID setups
> below. If you originally followed an earlier version of this guide, your container may be
> named `home-energy-manager` — remove it with `docker rm -f home-energy-manager` before
> using these commands. Your `home-energy-manager-data` volume and everything in it are
> untouched and will be picked up by the new container.

Check the container logs with:

```bash
docker logs -f givenergy-local
```

To update later:

```bash
docker pull psylsph/home-energy-manager:latest
docker stop givenergy-local
docker rm givenergy-local
docker run -d --name givenergy-local --restart unless-stopped -p 7337:7337 -v home-energy-manager-data:/root/.givenergy-local psylsph/home-energy-manager:latest
```

Your settings and history are stored in the `home-energy-manager-data` Docker volume and survive container restarts and image updates.

If you prefer to build the image yourself from a checkout, use Docker Compose instead:

```bash
# Build and start
docker compose up -d

# Rebuild after code changes
docker compose build && docker compose up -d
```

When using the Compose file from the repository, settings and history are stored in `~/.givenergy-local` on the host machine.

#### Migrating from a desktop install to Docker

You can move an existing Windows, macOS, or Linux desktop install into Docker without losing your settings or history. The app stores everything in a single folder, and the history database (`history.db`) is a plain SQLite file that is portable across platforms.

1. Copy these two files from your current install's config folder (Windows: `%USERPROFILE%\.givenergy-local\`, macOS/Linux: `~/.givenergy-local/`):
   - `settings.json` — your connection, tariff, and schedule config
   - `history.db` — your stored energy history
2. Place them in a directory on your Docker host, e.g. `~/.givenergy-local/`.
3. Start the container with that directory mounted as shown in the `docker run` or `docker compose` examples above. Your settings and history will pick up where you left off.

After launching, check the inverter IP on the Settings page — if your Docker host is on a different network than your old machine, the address may need updating. Stop the old desktop install before starting the Docker container so both don't poll the same inverter at once.

#### Docker on a Mac

This is the recommended way to run HEM on an [Intel Mac](#intel-macs). The
published image includes `linux/amd64`, which runs natively there, so the image
and command are the same as everywhere else:

```bash
docker run -d --name givenergy-local --restart unless-stopped -p 7337:7337 \
  -v home-energy-manager-data:/root/.givenergy-local psylsph/home-energy-manager:latest
```

Then open `http://localhost:7337`.

**Moving from the Mac app?** Keep your settings and history by mounting the
app's own folder instead of the named volume:

```bash
docker run -d --name givenergy-local --restart unless-stopped -p 7337:7337 \
  -v ~/.givenergy-local:/root/.givenergy-local psylsph/home-energy-manager:latest
```

Before you start it, turn off **Start on Login** (Settings → App in the Mac app)
and quit the app, so the two don't both talk to the inverter. See [Migrating from a desktop install to Docker](#migrating-from-a-desktop-install-to-docker)
for more.

- **Use `-p 7337:7337`, not `--network host`.** On a Mac, containers run inside
  a Linux virtual machine, and publishing the port works with every Docker
  setup. HEM only makes outgoing connections to the dongle, and those work fine
  from inside the VM.
- **Enter the dongle's IP address by hand.** The network scan will probably not
  find your inverter, because it scans the VM's network rather than your home
  network. Your router's device list shows the address.
- **Keep the Mac on and awake.** Set Docker to start when you log in, and stop
  the Mac sleeping (System Settings → Energy, or Energy Saver on older macOS).
- **Docker Desktop is free for personal use**, but it only supports the current
  macOS and the two before it. OrbStack needs macOS 14 or later.

**On an older macOS**, use one of these instead. Neither has been tested with
HEM on old macOS releases yet, so check their own requirements for the oldest
version they support:

- **[Colima](https://github.com/abiosoft/colima)** (free, open source, runs on
  Intel Macs) gives you Docker without Docker Desktop. Install it with
  `brew install colima docker`, or with MacPorts, which supports older macOS for
  longer than Homebrew. Then run `colima start` and the same `docker run` as
  above. To start it at login with Homebrew, run `brew services start colima`.
- **A Linux virtual machine** in VirtualBox or UTM running Debian or Ubuntu.
  Inside it, install the HEM `.deb`, the [headless install](#running-headless-as-a-background-service)
  or Docker. Use **bridged** networking so the VM sits on your home network and
  can find the inverter.

### Option 3: unRAID

If you use unRAID, you can run Home Energy Manager as a Docker container:

**1. Set up the project folder**

Open the unRAID terminal (Main UI → top-right >_ Terminal):

```bash
mkdir -p /mnt/user/appdata/givenergy-local
cd /mnt/user/appdata/givenergy-local
git clone https://github.com/psylsph/home-energy-manager.git .
```

**2. Create a Dockerfile**

```bash
nano Dockerfile
```

Paste this:

```dockerfile
FROM node:24-bookworm AS frontend
WORKDIR /app
COPY package*.json ./
RUN npm install
COPY . .
RUN npm run build

FROM rust:latest AS builder
WORKDIR /app
RUN apt-get update && apt-get install -y \
    pkg-config \
    libdbus-1-dev \
    libgtk-3-dev \
    libsoup2.4-dev \
    libjavascriptcoregtk-4.1-dev \
    libwebkit2gtk-4.1-dev \
    libayatana-appindicator3-dev \
    librsvg2-dev \
    && rm -rf /var/lib/apt/lists/*
COPY . .
COPY --from=frontend /app/dist ./dist
WORKDIR /app/src-tauri
RUN cargo build --release

FROM debian:trixie-slim
WORKDIR /app
RUN apt-get update && apt-get install -y \
    ca-certificates \
    libgtk-3-0 \
    libwebkit2gtk-4.1-0 \
    libayatana-appindicator3-1 \
    librsvg2-2 \
    libdbus-1-3 \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/src-tauri/target/release/givenergy-local /app/givenergy-local
COPY --from=frontend /app/dist /app/dist
EXPOSE 7337
CMD ["/app/givenergy-local", "--headless"]
```

Save with `Ctrl+O` → `Enter` → `Ctrl+X`.

**3. Build and run**

```bash
docker build --no-cache -t givenergy-local .
```

```bash
docker run -d \
  --name givenergy-local \
  --network host \
  -v /mnt/user/appdata/givenergy-local/data:/root/.givenergy-local \
  --restart unless-stopped \
  givenergy-local
```

Check it's running:

```bash
docker logs -f givenergy-local
```

Visit `http://[YOUR UNRAID IP]:7337` in a browser.

**4. Add to the unRAID Docker UI**

To manage it from the unRAID web interface:

1. Remove the container created above: `docker rm -f givenergy-local`
2. Go to the unRAID **Docker** page → **Add Container** → **Advanced Mode**
3. Set **Repository** to `givenergy-local`
4. Set **Icon URL** to `https://avatars.githubusercontent.com/u/84566103?s=200&v=4`
5. Set **Web UI** to `http://[IP]:7337`
6. Set **Network Type** to **Host**
7. Add a **Container Path** of `/root/.givenergy-local` with **Host Path** `/mnt/user/appdata/givenergy-local/data`

**5. Updating**

```bash
cd /mnt/user/appdata/givenergy-local
git pull
docker build --no-cache -t givenergy-local .
docker rm -f givenergy-local
docker run -d \
  --name givenergy-local \
  --network host \
  -v /mnt/user/appdata/givenergy-local/data:/root/.givenergy-local \
  --restart unless-stopped \
  givenergy-local
```

Your settings and history are preserved — only the app binary is replaced.

### Checking HEM is healthy from another machine

If you run HEM headless and watch it with a monitoring tool (Uptime Kuma, a cron job, your own script), point the tool at `/api/health` on the normal port. It needs no key, never reads the inverter, and is cheap enough to ask every minute:

```bash
curl -s http://solarpi:7337/api/health
```

It answers `healthy`, `degraded` or `unhealthy`, with HTTP **200** for the first two and **503** for `unhealthy`, so a tool that only checks the status code still works:

```json
{
  "status": "healthy",
  "version": "1.22.1",
  "uptime_s": 86400,
  "now": 1763800000,
  "checks": {
    "inverter":       { "status": "ok", "core": true, "detail": "connected", "last_ok": 1763799990, "age_s": 10 },
    "poll_loop":      { "status": "ok", "core": true, "last_ok": 1763799999, "age_s": 1 },
    "history":        { "status": "ok", "core": true, "last_ok": 1763799960, "age_s": 40 },
    "backup":         { "status": "ok", "core": false, "last_ok": 1763760000, "age_s": 40000 },
    "disk":           { "status": "ok", "core": false, "free_mb": 12000 },
    "notifications":  { "status": "disabled", "core": false },
    "weather":        { "status": "ok", "core": false, "last_ok": 1763799100, "age_s": 900 },
    "solar_forecast": { "status": "ok", "core": false, "last_ok": 1763790000, "age_s": 10000 },
    "octopus":        { "status": "disabled", "core": false }
  }
}
```

Each check's `status` is `ok`, `warn`, `fail`, `starting` or `disabled`. `last_ok` is when that part last worked (Unix seconds), `age_s` how long ago that was, and `detail` a short code saying what it found. Only the three `core` checks can make HEM `unhealthy`:

| Check | Fails when | `detail` codes |
|---|---|---|
| `inverter` | The latest reading is older than three polls (at least 3 minutes), so a dongle that drops and reconnects quickly doesn't fail it | `connected`, `reconnecting`, `disconnected` (the connection right now), `stale_reading` (connected but no new data), `no_reading`, `not_configured` |
| `poll_loop` | HEM's polling has stopped going round, even while the dongle isn't answering | `stuck`, `not_running` |
| `history` | Readings have waited too long to reach the history database (a full disk or a failing SD card), or it didn't open. Too long is five minutes, or two polls plus two minutes if that's longer | `not_written`, `unavailable`, `write_failed` (the latest write failed: only `degraded` until the wait runs out), `idle` (nothing written yet) |

During an outage the inverter's `last_ok` stays at the last reading HEM got, so `age_s` tells you how long it has been down.

The rest only make it `degraded`: `backup` (`last_failed`, `overdue`, `never`, `not_yet`), `disk` (the drive holding the history: `low_space` under 500 MB, `very_low_space` under 100 MB), `notifications` (`last_failed` when the latest message on any of your channels didn't get through, `none_sent`), `weather`, `solar_forecast` and `octopus` (`stale`, `never`, `not_yet`, and `last_failed` for Octopus when a sync couldn't read the account or any meter). A feature you've just switched on, or back on, gets time for its first update before it counts as `never` or `stale`. A feature you haven't set up is `disabled` and never counts. For five minutes after HEM starts, a missing first reading or poll beat shows as `starting`, so a restart shows as `degraded` rather than `unhealthy`. That grace doesn't cover setup problems: with no inverter address entered (`not_configured`), or a history database that didn't open, it's `unhealthy` straight away.

A sensible rule for a monitor: alert on 503, and on `degraded` only if it lasts more than half an hour. The answer contains only statuses, times and these codes: no serial numbers, settings or account details.

Writing your own client or status display? [HEALTH.md](./HEALTH.md) documents every field and code, with example clients and a JSON Schema.

---

## HTTPS over Tailscale

Home Energy Manager serves its web page over plain HTTP on port 7337. That's fine at home, but a few things want HTTPS: some phones only install a web page properly as a home-screen app over HTTPS, some browsers warn about HTTP pages, and a script sending a key to the [authenticated API](./REMOTE_CONTROL.md) shouldn't send it in the clear.

The simplest way to get a real HTTPS address, with no certificates to buy or renew, is [Tailscale](https://tailscale.com) on the machine that runs Home Energy Manager. Its `serve` command gives you an address like `https://hem-pi.tail1234.ts.net` that forwards to port 7337. Only devices signed in to your own Tailscale network (your *tailnet*) can open it, and Tailscale gets and renews the certificate itself.

Plain `http://<ip>:7337` keeps working on your home network alongside it, so nothing you use today changes.

### Step 1: Turn on HTTPS in Tailscale

In the Tailscale admin console, open the [DNS page](https://login.tailscale.com/admin/dns), turn on **MagicDNS** if it's off, then under **HTTPS Certificates** choose **Enable HTTPS**.

> Certificates are published in a public log that lists the machine's name (for example `hem-pi.tail1234.ts.net`), though nobody can reach it unless they're on your tailnet. If the machine's name says anything you'd rather keep private, rename it on the [Machines page](https://login.tailscale.com/admin/machines) first.

While you're on the Machines page, open the **⋯** menu for the machine that runs Home Energy Manager and choose **Disable key expiry**. Otherwise Tailscale signs that machine out after 180 days and the HTTPS address stops working until you sign it in again.

### Step 2: Put Tailscale where Home Energy Manager runs

Home Energy Manager always listens on port 7337 of the machine it runs on, so the same command works for every install. What differs is where Tailscale goes:

| How you run it | Where Tailscale goes |
|---|---|
| Desktop app (Windows, macOS, Linux) | On the PC. Install it from [tailscale.com/download](https://tailscale.com/download) and sign in. |
| [Headless Linux](#option-1-native) or [Raspberry Pi](#raspberry-pi-headless-server) | On the same machine: `curl -fsSL https://tailscale.com/install.sh \| sh`, then `sudo tailscale up`. |
| [Docker](#option-2-docker) or [unRAID](#option-3-unraid) | On the Docker host, not in the container, which stays as it is. This works with `--network host` / `network_mode: host` and with `-p 7337:7337`, because either way Home Energy Manager is on the host's port 7337. |
| [Proxmox VE LXC](#proxmox-ve-lxc) | Inside the container. See [Proxmox: give the container a TUN device](#proxmox-give-the-container-a-tun-device) first. |

If you've moved Home Energy Manager to another port (`--port 8080`, `HEM_PORT=8080`, or `-p 8080:7337` with Docker), use that port instead of 7337 in the next step.

### Step 3: Turn on the HTTPS address

On the machine where you installed Tailscale, run:

**Linux, Raspberry Pi, Docker host, Proxmox LXC:**

```bash
sudo tailscale serve --bg --https=443 http://127.0.0.1:7337
```

**Windows** (in PowerShell or Command Prompt):

```powershell
tailscale serve --bg --https=443 http://127.0.0.1:7337
```

**macOS** (in Terminal; the app's command-line tool lives inside the app):

```bash
/Applications/Tailscale.app/Contents/MacOS/Tailscale serve --bg --https=443 http://127.0.0.1:7337
```

It prints the address, something like `https://hem-pi.tail1234.ts.net`. You can show it again any time with `tailscale serve status`.

`--bg` makes it permanent: it comes back by itself after a restart, until you turn it off with `tailscale serve reset`. Without `--bg` it stops when you close the terminal.

### Step 4: Open it on your phone

1. Install the Tailscale app on your phone ([App Store](https://apps.apple.com/app/tailscale/id1470499037), [Google Play](https://play.google.com/store/apps/details?id=com.tailscale.ipn)), sign in to the same account and switch it on.
2. Open the address from Step 3 in Safari or Chrome. The very first visit can take several seconds while Tailscale fetches the certificate; after that it's quick.
3. Add it to your home screen as in [Step 4 of the phone guide](#step-4-add-it-to-your-home-screen-optional-but-nice).

The mini page works the same way: add `/mini` to the end of the address.

### Keeping it working after a restart

The `serve` setting survives a restart, but the address only works while Tailscale is connected and Home Energy Manager is running:

- **Linux, Raspberry Pi, Docker host, Proxmox:** Tailscale starts at boot by itself, so there's nothing to do.
- **Windows:** Tailscale starts at boot but disconnects until someone logs in. To keep it connected, right-click the Tailscale icon in the system tray and choose **Preferences → Run unattended**.
- **macOS:** turn on **Launch at login** in the Tailscale app's settings.
- **Desktop app on any system:** the HTTPS address only works while the app is open, so leave the PC awake and turn on **Settings → App → Start on Login** (see the [phone guide's tips](#it-doesnt-work--what-now)).

### Proxmox: give the container a TUN device

Tailscale needs the `/dev/net/tun` device, which an unprivileged LXC doesn't have. On the Proxmox host, with your container's ID in place of `<container-id>`:

```bash
pct set <container-id> --dev0 /dev/net/tun
pct reboot <container-id>
```

(Or in the Proxmox web UI: the container's **Resources → Add → Device Passthrough**, path `/dev/net/tun`, then restart it.) On Proxmox 7, which doesn't have that option, add these two lines to `/etc/pve/lxc/<container-id>.conf` instead and restart the container:

```text
lxc.cgroup2.devices.allow: c 10:200 rwm
lxc.mount.entry: /dev/net/tun dev/net/tun none bind,create=file
```

Then open a shell in the container with `pct enter <container-id>`, install Tailscale and run Step 3 there (without `sudo`, since you're already root).

If you'd rather not pass the device through, Tailscale can run without it in [userspace networking mode](https://tailscale.com/kb/1112/userspace-networking): inside the container, set `FLAGS="--tun=userspace-networking"` in `/etc/default/tailscaled` and run `systemctl restart tailscaled`. `tailscale serve` works the same way in that mode. Tailscale's own [LXC guide](https://tailscale.com/kb/1130/lxc-unprivileged) has more detail.

### Things to know

- **No login is added.** Anyone who can open the HTTPS address can see and control the inverter, as on your home network. Keep your tailnet to people you trust.
- **Every visitor looks local to Home Energy Manager.** The HTTPS address reaches it from the machine itself, so the authenticated API's key and port settings, normally changeable only on that machine, can be changed from any device on your tailnet.
- **The authenticated API can have its own HTTPS address.** Leave its listen address on `127.0.0.1` and give it a second port, e.g. `sudo tailscale serve --bg --https=8443 http://127.0.0.1:7338`, so the key only ever travels over HTTPS. See [REMOTE_CONTROL.md](./REMOTE_CONTROL.md).

### If it doesn't work

- **The address doesn't open at all:** check that Tailscale is switched on on the phone and that both devices show as connected in the Tailscale app. On the HEM machine, `tailscale serve status` should list the address.
- **An error page instead of the dashboard:** Tailscale is working but can't reach Home Energy Manager. Make sure it's running (on a server, `curl http://127.0.0.1:7337/api/status` should answer) and that the port in Step 3 is the one it uses.
- **A certificate error on the first visit:** HTTPS isn't enabled for your tailnet (Step 1), or the certificate is still being issued; wait a minute and reload.
- **The page loads but the figures never update:** the live updates travel over a WebSocket on the same address, which `tailscale serve` passes through. Check that Home Energy Manager itself is connected to the inverter (the same page over `http://<ip>:7337` should be updating too). If only the HTTPS address sticks, [open an issue](https://github.com/psylsph/home-energy-manager/issues) with your Tailscale version (`tailscale version`).

### Without Tailscale

If you only use Home Energy Manager at home and don't want Tailscale, a reverse proxy such as [Caddy](https://caddyserver.com) or nginx in front of port 7337 does the same job with your own domain and certificate (see [discussion #486](https://github.com/psylsph/home-energy-manager/discussions/486)). The same two notes apply: it adds no login, and every visitor looks local.

### Optional: Tailscale Funnel (public internet)

Funnel puts the same HTTPS address on the public internet, so a phone can open it without the Tailscale app. **Think hard before doing this:** Home Energy Manager has no login, so anyone who finds the address can control your battery and inverter. This guide is about tailnet-only access, and that's what we recommend.

If you still want it, Funnel replaces `serve` on the same port:

```bash
sudo tailscale funnel --bg --https=443 http://127.0.0.1:7337
```

Run the Step 3 command again to take it back to tailnet-only. Tailscale's [Funnel guide](https://tailscale.com/kb/1223/funnel) covers the rest.

---

## Running Multiple Instances

If you have more than one inverter, you can run multiple copies of the app. Each one needs its own config directory and HTTP port.

### Separate config directory

Set `GIVENERGY_LOCAL_CONFIG_DIR` to a different path for each inverter:

**Linux / macOS:**

```bash
# First inverter (default)
./givenergy-local

# Second inverter
GIVENERGY_LOCAL_CONFIG_DIR=~/givenergy-instance2 ./givenergy-local
```

**Windows (PowerShell):**

```powershell
$env:GIVENERGY_LOCAL_CONFIG_DIR = "C:\Users\You\givenergy-config-2"
.\givenergy-local.exe
```

### Separate HTTP port

Each instance needs a different port (default is 7337).

**Desktop app:** Change the port in **Settings → HTTP Port**, then restart.

**Headless:** Use the `--port` flag:

```bash
GIVENERGY_LOCAL_CONFIG_DIR=~/givenergy-server ./givenergy-local --headless --port 8080
```

If two instances share the same port, the second one will fail to start. Change the port before launching.

On Windows, [How do I run two copies of the app on Windows and start both at boot?](FAQ.md#how-do-i-run-two-copies-of-the-app-on-windows-and-start-both-at-boot) in the FAQ has the step-by-step version, including starting both at login.

---

## Restoring a History Backup

HEM takes a checked copy of `history.db` on a schedule (**Settings → History Backup**). Each copy is a single, self-contained file named `history-YYYYMMDD-HHMMSS.db` (the time is UTC), kept in the `backups` folder inside your config folder unless you chose another folder. Unlike copying `history.db` by hand, you don't need to worry about the `-wal` and `-shm` files with these.

To go back to a backup, for example after a failed disk, a corrupted database or a move to a new machine:

1. **Stop HEM.** Quit the desktop app, or stop the service or container (for example `sudo systemctl stop givenergy-local` or `docker compose stop`). Don't restore while HEM is running: it holds the database open and would overwrite your restore.
2. **Keep the current database, if there is one.** Rename `history.db` in the config folder to something like `history.db.old` so you can go back if you picked the wrong backup. If the current file is the problem you can delete it instead.
3. **Delete `history.db-wal` and `history.db-shm`** from the config folder if they exist. They belong to the database you just moved aside, and left behind they can hide or corrupt the restored history. On Windows they're hidden in Explorer by default, so turn on "Show hidden files" in File Explorer Options.
4. **Copy the backup you want into the config folder and name it `history.db`.** The newest `history-*.db` is usually the one you want. Copy it rather than moving it, so the backup is still there if something goes wrong.
5. **Start HEM.** Your charts, costs and planner profile pick up from the backup. Anything recorded after that backup was taken isn't in it. If HEM kept recording after the data was lost, the newer readings are in the file you set aside in step 2.

The config folder is `%USERPROFILE%\.givenergy-local\` on Windows and `~/.givenergy-local/` on Linux and macOS. To restore onto a different machine, run HEM there once first so it creates the folder, quit it, then follow the steps above.

If you ticked the option to include `settings.json` in your backups, the copy is named `settings-YYYYMMDD-HHMMSS.json`. Restore it the same way, with HEM stopped, by copying it over `settings.json` in the config folder. It contains your Octopus key and alert tokens, so keep the backup folder private.

---

## Copying Settings to Another PC

All app configuration lives in a single folder. You can copy it to a second machine to avoid setting everything up from scratch — useful when moving to a new PC, or running a spare machine at home to keep charge schedules active while you're away.

### What to copy

Everything the app needs is in one directory:

- **Windows:** `%USERPROFILE%\.givenergy-local\`
- **Linux / macOS:** `~/.givenergy-local/`

| File | Needed? | What it holds |
|---|---|---|
| `settings.json` | **Yes** | Inverter connection, tariff rates, Cosy charge slots, discharge slots, Agile config, load limiter, auto-winter, alerts, Octopus integration, and all other app settings |
| `settings.json.bak` | Optional | Automatic backup of the previous `settings.json` — handy as a safety net |
| `history.db` | Optional | Stored graph history (energy totals, power readings over time). Copy it if you want charts to pick up where they left off; skip it to start fresh on the new machine |
| `history.db-wal`, `history.db-shm` | **Never copy** | SQLite write-ahead log and shared-memory index that only exist while HEM is running. The `-shm` file in particular is transient shared memory, not database content — copying it can make the new machine trust a stale index and read empty history. Delete both on the destination before copying `history.db` over. See step 2. |

You do **not** need `logs/` or `backup/` — those are runtime log files and internal backups. The `backups/` folder holds your scheduled history backups: leave it behind, or see [Restoring a History Backup](#restoring-a-history-backup) to use one.

### Steps

1. Install the app on the second PC and run it once so it creates the config folder, then close it.
2. Copy `settings.json` (and optionally `history.db`) from the first PC's config folder into the second PC's config folder, overwriting the defaults.

   **If you are copying `history.db` to bring your chart history across:** HEM must be stopped on the source PC when you copy it — a database copied while HEM is running is not a consistent snapshot, even if you also copy the `-wal` and `-shm` files alongside it. On the destination, delete any existing `history.db-wal` and `history.db-shm` first (they belong to whatever database was there before and will hide or corrupt your copied data), then copy `history.db` over on its own. The next HEM launch recreates the `-wal` and `-shm` files for the new session. Never copy `history.db-shm` itself: it is transient shared memory, not database content, and a stale copy can make the new machine read empty history even though the database file is fine. On Windows, `history.db-wal` and `history.db-shm` are hidden in Explorer by default — turn on "Show hidden files" in File Explorer Options if you need to see and delete them.

   The same caution applies to scheduled backups: a backup script that rsyncs or copies the config folder while HEM is running produces sets that can be internally inconsistent. If your backup copies are meant to restore history onto another machine, either stop HEM before the backup runs, or have the script take a consistent snapshot with `sqlite3 ~/.givenergy-local/history.db ".backup /path/to/backup/history.db"` (works even while HEM is running) and copy only that file. HEM's own scheduled backups (Settings → History Backup) are already consistent single files, so copying the newest `history-*.db` is the simplest option.
3. Launch the app on the second PC — your charge schedules, tariff rates, and all other settings will be there.

### If both PCs will run at the same time

If the two machines will ever connect to the same inverter simultaneously, give them different HTTP ports to avoid conflicts: change the port under **Settings → HTTP Port** on one of them before launching.

---

## Building from Source (for Developers)

If you want to contribute or build from source, install the
[Linux source-build dependencies](#linux-source-build-dependencies) first when
building a desktop bundle on Debian, Ubuntu, or LMDE.

```bash
# 1. Install dependencies
npm install
cargo install tauri-cli

# 2. Build the frontend
npm run build

# 3. Build and run
cd src-tauri && cargo tauri dev
```

The frontend must be built before the Rust binary — the server needs the `dist/` folder to serve the UI.

See [DESIGN.md](./DESIGN.md) for full architecture documentation.

### Building on macOS

This is how to get a native app on an [Intel Mac](#intel-macs), or on any Mac
if you'd rather build it yourself. It needs **macOS 11 or later** (Node.js 22,
the oldest version the build supports, won't install on anything earlier) and a
few GB of free disk space, and the first build takes a while. On an older Mac,
use [Docker on a Mac](#docker-on-a-mac) instead.

1. Install Apple's command-line tools, [Rust](https://rustup.rs) and
   [Node.js](https://nodejs.org/en/download) 22 or later. Node.js 24 and later
   need macOS 13.5, so on macOS 11–13.4 pick the Node.js 22 installer:

   ```bash
   xcode-select --install
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   ```

2. Get the source and check out a **release tag**, not `master`, which can hold
   unfinished work. Pick the latest tag from the
   [Releases page](https://github.com/psylsph/home-energy-manager/releases), for
   example `v1.35.0`:

   ```bash
   git clone https://github.com/psylsph/home-energy-manager.git
   cd home-energy-manager
   git checkout v1.35.0
   ```

3. Build it:

   ```bash
   npm ci
   npm run build
   cargo install tauri-cli --locked
   cargo tauri build --bundles app,dmg
   ```

4. The app is at `src-tauri/target/release/bundle/macos/Home Energy Manager.app`
   and the disk image is in `src-tauri/target/release/bundle/dmg/`. Copy the app
   to your **Desktop** or **Home folder**, not `/Applications`: the build is
   only ad-hoc signed, and macOS 26.5 and later block that from `/Applications`.
   If macOS refuses to open it (for example after copying it from another
   machine), clear the quarantine flag:

   ```bash
   xattr -d com.apple.quarantine ~/Desktop/Home\ Energy\ Manager.app
   ```

   If it still refuses, go to **System Settings → Privacy & Security** and click
   **Open Anyway**.

**Updating:** the update banner tells you when a new version is out, but there's
no Intel download to fetch, so repeat steps 2–4 with the new tag
(`git fetch --tags`, then `git checkout` the new one). Your settings and history
in `~/.givenergy-local/` are kept.
