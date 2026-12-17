# FAQ

Common problems and solutions for Home Energy Manager.

---

### The app shows "Waiting for data" and never loads

This usually means the app can't reach your inverter. Check the following:

1. **Inverter IP address** — Go to **Settings** and make sure the IP address matches your GivEnergy data adapter. You can click **Scan Network** to find it automatically.

2. **Same network** — Your computer/phone must be on the same WiFi or wired network as the inverter. VPNs, guest networks, and VLANs can block the connection.

3. **Firewall** — When the app first starts, your operating system may ask for permission to access the network. If you missed or denied this prompt:
   - **Windows**: Open **Windows Defender Firewall** → **Allow an app through firewall** → find **Home Energy Manager** and check both Private and Public networks. Or restart the app to trigger the prompt again.
   - **macOS**: Open **System Settings** → **Network** → **Firewall** → make sure Home Energy Manager is allowed.
   - **Linux**: Check `ufw status` or `iptables` — you may need to allow port 8899 outbound and port 7337 inbound.

4. **Restart the app** — Sometimes a clean restart resolves connection issues.

---

### The app can connect but the official GivEnergy app can't (WiFi-UART mode)

If you've recently factory-reset your data adapter (the small WiFi or Ethernet
dongle connected to your inverter), you may need to check the **WiFi-UART**
setting on the dongle's internal web page:

1. Find your inverter's IP address and enter it in a browser (you may need to
   be on the same network with the dongle in access-point mode).
2. Log in to the dongle's configuration page (default credentials are often
   printed on the dongle itself).
3. Look for a **WiFi-UART** or **Working Mode** setting.
4. Make sure it's set to **Server** — not **Client**.

When the dongle is in **Client** mode, the app (and the official app) can't
communicate with the inverter even though the cloud portal shows it as online.
This is a common issue after a factory reset, as the default may be Client.

---

### I can't access the dashboard from my phone or tablet

The dashboard runs a local web server on port **7337**. To access it from another device:

1. Go to **Settings → Network Access** and note the URL shown (e.g. `http://192.168.1.x:7337`).
2. Open that URL in a browser on your other device.
3. If it doesn't load, check your firewall settings (see above).
4. Make sure both devices are on the same network.

To reach it away from home, or over `https://`, see [HTTPS over Tailscale](./INSTALL.md#https-over-tailscale).

---

### I updated the app, but Settings still shows the old version

This usually means an older copy of the app is still running in the background.
Home Energy Manager runs a local web server on port **7337**; if the old app
still owns that port, a newly opened app window can show the old app's frontend
and version number.

**Fix**:

1. Close Home Energy Manager / GivEnergy Local.
2. Check Activity Monitor or `ps` for any remaining `givenergy-local` process and stop it.
3. Reopen the app. If unsure, reboot and then open the app again.

If the version still shows as old after the above:

1. **Hard refresh** the app window with `Cmd+Shift+R`.
2. Or clear the Tauri webview cache:

   ```bash
   rm -rf ~/Library/Caches/com.givenergy.local/
   ```

   Then reopen the app.

This last step removes any stale Service Worker from a previous version
that may be intercepting requests and serving cached old JS.

---

### The app shows a blank/white window but the backend (port 7337) is fine

If you can still load the dashboard from another device's browser at
`http://<this-mac's-ip>:7337` but the Tauri window itself is blank, the
embedded WebKit WebView is holding onto corrupt local state (a cached
`index.html` pointing at asset filenames from a previous version, or a
broken Service Worker / localStorage entry from an old install). The
backend is unaffected because it runs in a separate process — only the
renderer is wedged.

**Fix** — quit the app fully (Cmd+Q, don't just close the window), then
in Terminal:

```bash
rm -rf ~/Library/Caches/com.givenergy.local \
       ~/Library/WebKit/com.givenergy.local \
       ~/Library/Application\ Support/com.givenergy.local/EBWebView
```

Then reopen the app. That clears the WebView's HTTP cache, Service
Worker registrations, and IndexedDB / localStorage without touching your
settings or inverter history (those live under
`~/.givenergy-local/`).

If the white screen returns after another update, please open an issue —
we'd like to know so we can fix it at the source rather than have users
nuke their cache each time.

---

### On Linux, the spinner or other animations freeze in the app window

On some Linux desktops the app window shows the waiting spinner (or the
power-flow animation) as a still picture, although the numbers around it
keep updating. The page is fine: the same dashboard animates normally in a
browser at `http://<this-computer's-ip>:7337`. The cause is WebKitGTK's GPU
compositing, which can stall animations on some graphics setups (it was seen
on an AMD Radeon under X11).

**Fix** — start the app with compositing turned off:

```bash
WEBKIT_DISABLE_COMPOSITING_MODE=1 givenergy-local
```

It has to be set before the app starts, so to make it permanent put it in
the launcher, not in the app. Copy the app's `.desktop` file to
`~/.local/share/applications/` and change its `Exec=` line to
`env WEBKIT_DISABLE_COMPOSITING_MODE=1 givenergy-local`.

Raspberry Pi installs already do this automatically. The wrapper in
[INSTALL.md](INSTALL.md) sets this variable too, if you prefer a script.
The Docker image runs headless, with no window, so it isn't affected.

---

### On macOS, the app says it "can't be opened because it is from an unidentified developer"

1. Right-click (or Control-click) the app and select **Open**.
2. Click **Open** again in the confirmation dialog.
3. This only needs to be done once — macOS will remember your choice.

If the right-click → Open method doesn't work:

1. Open **System Settings** → **Privacy & Security**.
2. Scroll down to the **Security** section.
3. You should see a message saying "Home Energy Manager was blocked from opening."
4. Click **Open Anyway**.

> ⚠️ Only do this if you are comfortable trusting the app. Home Energy Manager is open source — you can [inspect the code](https://github.com/psylsph/home-energy-manager) yourself.

### On macOS 26.5+, the app launches but the web UI never loads

This can happen for two reasons:

**1. App is installed in /Applications** — macOS 26.5 blocks ad-hoc signed
binaries from running inside `/Applications`, even when launched directly from
terminal (not just `open`). **Fix**: Move the .app to your Desktop or home
folder instead.

```bash
mv "/Applications/Home Energy Manager.app" ~/Desktop/
```

Then launch from there — it will work as long as the binary isn't in a system-
protected directory.

**2. Gatekeeper blocking `open`** — When you use `open` (or double-click the
app in Finder), macOS may silently block the web server. **Workaround**: Run
the binary directly:

```bash
"$HOME/Desktop/Home Energy Manager.app/Contents/MacOS/givenergy-local"
```

Or use the `launch.command` convenience script from the project root.

> Note: The old `spctl --add` command-line workaround is no longer supported on
> macOS 26.5.

**3. Running an old Intel build on Apple Silicon** — An Intel `.dmg` from
v1.34.0 or earlier crashes silently under Rosetta on macOS 26.5+ with no error
output. Reinstall using the `macOS-Apple-Silicon-...dmg` download instead.

---

### Which macOS download should I use?

Use the `macOS-Apple-Silicon-...dmg` download. It's the only macOS download,
and it runs on every Mac with Apple Silicon (M1 and later).

---

### Does HEM still support Intel Macs?

Not as a Mac app any more. GitHub's Intel Mac build machines kept failing to
turn up, so some releases went out without an Intel download, and Apple has
stopped making Intel Macs. The last release with an Intel download is
**v1.34.0**. You can still run HEM on an Intel Mac, though. In order of
preference:

1. **Docker (recommended).** The Docker image runs natively on an Intel Mac and
   gets every release. See [Docker on a Mac](./INSTALL.md#docker-on-a-mac),
   which also covers Colima and a Linux VM for older macOS versions.
2. **Put Linux on it.** An old Intel Mac makes a good always-on HEM box running
   Debian, Ubuntu or Linux Mint. See [Linux on an old Mac](./INSTALL.md#linux-on-an-old-mac).
3. **Stay on v1.34.0.** It's still on the [Releases page](https://github.com/psylsph/home-energy-manager/releases/tag/v1.34.0),
   but won't get fixes or new features. Back up `~/.givenergy-local/` before
   installing it over a newer version's settings and history.
4. **Build it yourself.** See [Building on macOS](./INSTALL.md#building-on-macos);
   you'll need to rebuild for each new version.

---

### The network scan doesn't find my inverter

- Make sure your inverter's data adapter is powered on and connected to your router.
- The scan probes port **8899** and verifies the GivEnergy Modbus protocol — only genuine GivEnergy devices will appear.
- Try entering the IP address manually if you know it (you can find it in your router's device list).

---

### The app was working but stopped updating

- The connection to the inverter may have dropped. The app reconnects automatically — wait 30 seconds.
- Check that your inverter's data adapter hasn't rebooted or lost its network connection.
- If you've changed or reset your router recently, the inverter has probably moved to a new IP address — see [I got a new router and the app can't find my inverter](#i-got-a-new-router-and-the-app-cant-find-my-inverter).
- If the problem persists, restart the app.
- If the app keeps failing to connect and shows a "Can't reach the dongle" message, see [The app says it can't reach the dongle](#the-app-says-it-cant-reach-the-dongle).

---

### The app says it can't reach the dongle

After five failed connection attempts the app suggests the dongle (the small
WiFi or Ethernet adapter on the inverter) has locked up. There are two ways to
get it going again, gentlest first.

1. **Restart just the dongle from its own web page.** If the app can find the
   page, the message shows an **Open Dongle Page** button; in developer mode
   the same button is under **Control → Dongle Web Page**. Otherwise type the
   inverter's address into a browser, using the **Host** shown on the Status
   page: `http://192.168.1.50/home.html` on the older dongles, or
   `https://192.168.1.50/web/info` on the newer AIO 2 and Gateway 2 ones (your
   browser will warn about the certificate; that is expected). Log in, then
   choose **Device Management** and **Restart**. The usual login is `admin` /
   `admin` unless you've changed it; the newer dongles may want `admin` /
   `123456`, and some use the inverter serial number as the password. This
   restarts only the dongle, not the inverter.
2. **Power-cycle the inverter.** A locked-up dongle often doesn't answer its web
   page either. Switch the inverter's AC isolator off for 30 seconds, then on;
   it should reconnect within a few minutes.

If the dongle isn't on your network at all, join its own WiFi hotspot and open
`http://10.10.100.254` instead.

---

### I got a new router and the app can't find my inverter

Home Energy Manager remembers your inverter by its IP address. A new router
(or a factory-reset one) usually hands out different addresses, so the app keeps
trying the old one and never connects. To get going again:

1. **Get the data adapter back on your network.** An Ethernet adapter rejoins
   by itself once it's plugged into the new router. A WiFi dongle only rejoins
   if the new router uses exactly the same WiFi name and password as the old
   one. If not, you'll need to connect the dongle to the new network first
   (using the GivEnergy app, or the dongle's own setup page in access-point
   mode). The app can't find the inverter until this step is done, and you'll
   know it worked when the dongle shows up in your router's device list.
2. **Find its new address.** Go to **Settings** and click **Scan Network**,
   then click the inverter it finds. If the scan comes up empty, look for the
   dongle in your router's device list (see
   [How do I find my inverter's IP address?](#how-do-i-find-my-inverters-ip-address)).
   Don't be surprised if the address looks quite different: many routers use
   `192.168.0.x` where the old one used `192.168.1.x`, or something else
   entirely.
3. **Save it.** Check the new address is in the **Inverter Address** field and save. The
   app reconnects within a few seconds. Your history, schedules and other
   settings are kept.
4. **Stop it changing again.** In your new router's admin page, look for
   **DHCP reservation**, **static lease** or **always use this IP address**
   and set it for the GivEnergy dongle. The inverter then keeps the same
   address after power cuts and router restarts.

While you're there, check a few other things that may have moved too:

- **EV Charger** — if you've set one up, it will probably have a new address
  as well. Use **Scan Network** in the EV Charger section of Settings.
- **Phones and tablets** — if you open the dashboard in a browser using the
  address of the computer running the app, that address may have changed as
  well. See [I can't access the dashboard from my phone or tablet](#i-cant-access-the-dashboard-from-my-phone-or-tablet).
- **Home server or Proxmox installs** — if the machine running the app has a
  new address, update any bookmarks, reverse proxy or Home Assistant setup
  that points at it. Tailscale addresses don't change.

---

### How do I find my inverter's IP address?

1. Open your router's admin page (usually `http://192.168.0.1` or `http://192.168.1.1`).
2. Look for a device list or DHCP client list.
3. Search for a device named "GivEnergy" or look for the data adapter's MAC address (printed on the device).
4. The IP address will be something like `192.168.1.x`.

Alternatively, use the **Scan Network** button on the Settings page.

---

### Home, grid and battery power don't add up

Running off the battery with no solar, you might see something like Battery
**600 W**, Home **500 W** and Grid **0 W**, and wonder where the other 100 W
went. Nothing is wrong. HEM shows what the inverter measures, and it measures
each figure at a different point:

- **Battery** is measured on the battery side, before the inverter converts it
  to the AC your house uses.
- **Home** and **Grid** are measured on the AC side, by the inverter's own load
  reading and the grid CT clamp.

```mermaid
flowchart LR
    B["Battery<br/>600 W<br/>(DC side)"] --> I["Inverter<br/>DC to AC"]
    I --> A["AC Output<br/>525 W"]
    A --> H["Home<br/>500 W"]
    G["Grid<br/>0 W"] --- H
    I -.-> L1(["about 75 W<br/>conversion loss"])
    A -.-> L2(["about 25 W<br/>inverter's own use and<br/>measuring differences"])
```

Converting between the two costs power. Most of the gap is that conversion
loss, and the rest is the inverter's own running load and small differences
between its measuring points. The loss is a fairly fixed few tens of watts, so
it looks large at low loads (10–20% at 500 W) and shrinks to a few percent when
the house is busy.

To see the split, open the **Inverter** page: **AC Output** is what the inverter
delivers after conversion, and **Conversion Loss** is the difference. Compare
**AC Output** with Home and Grid and the gap is usually only 20–30 W.

Some apps work out one of the figures from the other two, usually home as
battery + solar − grid, so their numbers always balance exactly. That hides the
loss rather than removing it. On a **Gateway**, the battery figure is already
measured on the AC side, so the gap is smaller there; older versions of HEM
worked out the Gateway's grid figure the same way, which is why it used to add
up exactly.

The flow threshold (**Settings → Panel Controls → Energy Flow Diagram**)
doesn't cause this. It only shows readings below the threshold as 0 W, and HEM's filtering of
bad readings only steps in for impossible values or sudden jumps of several
kilowatts.

---

---

### How do I set up Telegram, ntfy, or Pushover notifications?

See the **[Notification Setup Guide](NOTIFICATIONS.md)** for step-by-step
instructions on all three channels.

---

### How does the Planner tab work?

The Planner tab (called Forecast in older versions) looks three days ahead and
tells you whether tonight's cheap-rate window needs a grid charge, and how much.
It combines live weather data (Open-Meteo — free, no account or API key needed)
with your own history:

- **Solar** is calibrated against your actual generation over the last two weeks, so the prediction learns how your panels really perform. Until roughly five usable days of history exist, the prediction is marked *preliminary*.
- **Consumption** is learned from your household's typical hourly usage.
- **Battery projection** simulates your charge level hour by hour. When it would dip below your **Minimum battery level**, the planner recommends an overnight grid charge — sized to the smallest charge that holds that floor and placed in your cheapest import tariff window. Press **Apply** to write the charge slot to the inverter.

Set the **Minimum battery level** to `0%` if you never want the planner to charge
from the grid. A minimum at or below your inverter's battery reserve means the
planner only charges when the battery would otherwise run empty and draw from
the grid before the next cheap period.

**Automatic planning** saves you pressing Apply every evening. The plan covers one
charge, for the next cheapest import window, and it is re-sized once a day, not
once per window. Turn on **Auto-refresh charge plan** and the app re-sizes the
charge from your live battery level 30 minutes before that window and rewrites
charge slot 1. Turn on **Apply charging plan automatically** instead and you choose
how far ahead it applies (up to two hours), and you get a notification saying what
it did, or why no charge was needed. With neither on, the plan changes only when
you press Apply.

**Export opportunities** appear when your export tariff pays more at certain
times. The Planner shows how much you could sell from the battery, when, and
what it should earn, without dropping below your minimum battery level.

For charge recommendations to appear, make sure your import tariff windows are
configured under **Settings → Energy Tariffs**.

---

### Which charging mode should I use with the Planner?

**Standard.** The Planner doesn't read your charging mode at all — it works out
the charge itself and writes it to charge slot 1 when you press **Apply** or
switch the automatic planning on, arming Timed Charge as it does.

The one mode that does hold it back is **Adaptive Charge**: that one sets the
charge rate, so while it is running the Planner's automatic writes wait instead
of fighting it over the rate.

**Don't point Cosy mode at the Planner.** Cosy mode (Control → Charging Mode →
Cosy) is a separate, older feature with its own up to three force-charge slots.
It ignores your tariff windows and knows nothing about the Planner — and it
writes charge slot 1 too, so with both on each overwrites the other's schedule.

**Where the Planner gets its cheap windows** is **Settings → Energy Tariffs** —
the same Import windows the History page costs use. They're in half-hour steps
and must cover the whole day with no gaps or overlaps (the last one ends 23:59),
up to 10 of them. A tariff like Octopus Cosy needs six: its three cheap windows
plus the rate for the hours in between. With an Octopus account connected you
can set them to **From Octopus** in Energy Tariffs, and HEM fills them in from
your agreement and keeps them up to date after each sync; otherwise they're
yours to keep up to date. Tariffs that change every half hour, such as Agile,
stay manual. The Planner then charges in whichever window is cheapest.

By default the Planner makes one plan a day, for the cheapest window that's
still ahead. It ranks windows by rate first. If two windows have the same rate,
it picks the one later today over the one tomorrow, even when the tomorrow window
is longer. If the same-rate windows both fall today or both fall tomorrow, the
longer one wins. So a 22:00–00:00 window can win over a 04:00–07:00 window at the
same rate if it's still ahead today, and three cheap periods a day give one
charge, which has to last the whole day. If you want the Planner to use a
particular window, make its rate the lowest in your tariff.

On a tariff with several cheap periods at the same price, such as Cosy, turn on
**Plan Every Cheap Window** in Plan Settings (it only appears on such a tariff).
The Planner then plans the next cheap period instead, and the automatic plan runs
before each one: at your auto-apply lead time, or 30 minutes before with the
nightly refresh. Each charge only has to keep your minimum until the following
cheap period, so a sunny day can plan a morning charge and skip the afternoon one.
Rates within 0.05p of the cheapest count as the same price, and touching slots at
that price are one cheap period. If HEM is off or asleep until more than 10
minutes into a cheap period, that period isn't planned, and charge slot 1 keeps
the times it was last given until the next plan. Unlike Cosy
mode, which charges in every cheap window regardless, it charges only what each
gap needs.

---

### How do I stop the battery discharging into the car, or another large load?

The **Load Discharge Limiter** on the Control page watches your home load and
pauses battery discharge when it stays above a threshold, then restores normal
Eco when the load falls back. This is the setting to use if something like a car
charger pulls the battery down whenever it starts. On inverters with the
native discharge pause it uses that, so holding the battery no longer charges
it; on older models it holds the battery at its current SOC instead of raising
the minimum SOC to 100%.

Put the **Load Threshold** above your ordinary house load but below what the
large load draws, and set the **Activation Window** to the hours you care about.
For a 7.4 kW charger during peak-rate hours, for example:

- **Load Threshold**: `7.0 kW` — a 7.4 kW charge plus house load is comfortably
  above this, while ordinary evening use is well below it.
- **Activation Window**: `08:00` to `23:00` — your peak hours. Outside them the
  limiter does nothing, so the battery supports the house as usual overnight and
  during cheap-rate hours.
- **Pause / Recovery Delay**: how long the load must stay above the threshold
  before discharge pauses, and below it before discharge resumes. The default
  **5 minutes** suits most homes.

Switch **Enable** on (that saves straight away), set those values, then **Save**. While the limiter is
holding the battery down the house runs on grid — what you want when the large
load is on a cheap rate, but worth knowing if it isn't. Switching **Enable**
off releases the pause straight away; if another HEM feature is still holding
the battery, the card says which one.

Two things it needs:

- **Load the inverter can see.** `home_power` comes from the inverter's own load
  register, so a charger wired upstream of your CT clamp is invisible to it.
  Check the **Home Power** figure on the Control page while the car is charging
  — it should jump by roughly the charge rate. If it doesn't move, the limiter
  has nothing to trigger on.
- **Eco mode, and the app running.** The limiter is implemented inside HEM and
  only operates while the battery is in Eco mode; the card warns you if you're
  in Timed or Export.

---

### How do I see my car's charging separately from my home use?

If you don't have a GivEnergy EV charger that HEM reads, the car's charging is
mixed into **Home** everywhere: History, the Power page, the Today bars, the
daily report and the Planner's forecast. HEM can estimate it from the load it
already records, in a house where nothing but the car pushes the home load past
a known level.

Go to **Settings → EV Charger → Car Charging Estimate** and set:

- **Car Charging Threshold**: a load above your ordinary house load but below
  what the house and the car draw together, for example `3.0 kW` for a 7 kW
  charger. Any minute above it is treated as the car charging. Leave it empty
  to turn the estimate off.
- **Charger Current**: your charger's current in amps (`32` for a 7 kW
  single-phase unit). The car is taken to draw that many amps at your grid
  voltage, about 7.4 kW at 32 A, and never more than the home load. This
  assumes a single-phase charger.

Then **Save Car Charging**. You'll see:

- **History**: the Home tab splits **Home (Excl. Car)** from **Car Charging**,
  and the Cost tab has a **Car Charging Cost** line.
- **Power**: the live tile becomes **Home** and **Car Charging**, and the
  Consumption Report (with its CSV and HTML export) lists the car and what it
  cost.
- **Status**: the charge post on the diagram lights up while the car charges,
  and the Today **Energy Out** bar splits **Car Charging** from **Home Use**.
- **Daily report and Telegram `/today`**: a **Car** line with its energy and
  its cost "from import".
- **Planner**: the car is left out of the consumption forecast with the same
  rule, so a night the car charged doesn't make it plan a bigger charge every
  night. The threshold shows there read-only; change it in Settings.

It is an estimate, worked out when the data is read, so changing the threshold
or the current re-works your past history too and nothing extra is stored. If
HEM reads a GivEnergy EV charger, that charger's own measured power is used
instead for the minutes it recorded. The car's **cost** counts only the part of
its energy that came off the grid, priced at the import rate of the moment;
energy that solar or the battery supplied is free. It is part of your Import
Cost, not an extra.

It only works if the car is the one thing that takes the load past the
threshold. A heat pump, an electric shower or an oven that does the same will
be counted as the car, so leave the estimate off in that case.

To hear when the car starts and stops charging, switch on **Car Charging
Started or Finished** under **Settings → Notifications**. It needs the
threshold; a GivEnergy charger that HEM reads then supplies the figure instead
of the estimate.

---

### I added a battery and my old battery's health history now shows under the new one

Older releases recorded the **Battery Health** panel's history by each battery's
position in the stack, not by its serial number. Adding a Gen 3 battery to a
Gen 2 system makes the new Gen 3 the master and the Gen 2 the second battery,
so the Gen 2's earlier history ended up under the Gen 3. Your main history
(power, SOC, daily totals) covers the whole system and isn't affected. See
[issue #427](https://github.com/psylsph/home-energy-manager/issues/427) for the
background.

Newer releases record each battery's serial alongside its days (once the serial
has read back the same several times in a row, so one corrupt read can't split a
battery in two) and show the history under the slot the battery sits in now. If
you add a battery on a newer release, you don't need to do anything: the old
battery's history, including the days before the upgrade, follows it to its new
position.

The statements below are only for a battery you added **before** upgrading,
because HEM can't tell afterwards which battery those days belonged to. They
assume you went from **one battery to two**. With more batteries, or if a
battery was replaced in the same position, don't run them: open an issue and
we'll work out the right ones with you.

You can move the old rows across with the SQLite command-line tool:

- **Linux / Raspberry Pi**: `sudo apt install sqlite3`
- **macOS**: already installed
- **Windows**: download the "sqlite-tools" zip from
  [sqlite.org/download.html](https://sqlite.org/download.html) and put
  `sqlite3.exe` in your `%USERPROFILE%\.givenergy-local` folder

If you'd rather not type commands, [DB Browser for SQLite](https://sqlitebrowser.org/)
works too: open the file, paste the statements into the **Execute SQL** tab and
click **Write Changes**.

1. **Back up first, while the app is running.** In **Settings → History
   Backup**, click **Back Up Now**. This makes a checked copy of the whole
   database, named `history-<date>-<time>.db`, in the backup folder shown
   there. Copy that file somewhere else too, because older backups are deleted
   as new ones are made.
2. **Close Home Energy Manager completely.** It writes its battery figures out
   on shutdown. On Proxmox, stop the service with
   `systemctl stop home-energy-manager`; with Docker, stop the container.
3. **Open the database.** Where it lives depends on how you run HEM:

   | Install | Folder |
   |---|---|
   | Desktop app on Linux or macOS | `~/.givenergy-local` |
   | Desktop app on Windows | `%USERPROFILE%\.givenergy-local` |
   | Proxmox LXC (inside the container) | `/var/lib/givenergy-local` |
   | Docker with our `docker-compose.yml` | `~/.givenergy-local` on the host |

   With a plain `docker run`, or your own volume mapping, it's the host
   folder you mapped to `/root/.givenergy-local`.

   On Linux, macOS, Proxmox or Docker (on Proxmox, as root in the
   container's console):

   ```sh
   cd ~/.givenergy-local    # or the folder from the table
   sqlite3 history.db
   ```

   On Windows, in PowerShell:

   ```powershell
   cd $env:USERPROFILE\.givenergy-local
   .\sqlite3.exe history.db
   ```

4. **Check what's recorded.** `module_index` 0 is the first battery (the
   master) and 1 is the second:

   ```sql
   SELECT module_index, MIN(day), MAX(day), COUNT(*)
   FROM battery_health_daily GROUP BY module_index;
   ```

   Carry on only if you see exactly two rows, `0` and `1`, and the first day
   for `1` is the day you fitted the new battery. If it says
   `no such table`, you're in the wrong folder: type `.quit` and check the
   table above. Anything else, type `.quit` and open an issue.

5. **Move the old rows.** Put the first day for `1` from step 4 in place of
   `2026-10-20` in both statements. The delete removes the first battery's row
   for that day, because it mixes both batteries. The update moves everything
   before that day to the second battery. The last statement clears the cell
   spread alerts, which are also kept by position; any battery still flagged
   is alerted once more at the next daily check:

   ```sql
   DELETE FROM battery_health_daily
   WHERE module_index = 0 AND day = '2026-10-20';

   UPDATE battery_health_daily SET module_index = 1
   WHERE module_index = 0 AND day < '2026-10-20';

   DELETE FROM meta WHERE key = 'battery_health_alerts';

   .quit
   ```

6. **Start the app again.** Each battery should now show its own history. If
   anything looks wrong, close the app, delete `history.db-wal` and
   `history.db-shm` from the database folder if they're there, and copy your
   backup from step 1 over `history.db`.

---

### How do I run two copies of the app on Windows and start both at boot?

Use this if you have two inverters (for example an All-in-One and an AC-coupled
inverter) and want each one to have its own copy of the app, both starting when
Windows does. Each copy needs its own **settings folder** and its own **HTTP
port**, otherwise they overwrite each other's settings and history, and the
second can't start.

The first copy is the normal install and starts with the **Start on Login**
switch. The second copy can't use that switch, because Windows would start it
with the first copy's settings folder. It starts from a small batch file in the
Windows Startup folder instead.

1. **Set up the first copy.** Open the app, go to **Settings → App** and turn on
   **Start on Login**. Leave its HTTP Port at `7337`. Optionally turn on
   **Minimise to Tray** and **Start Hidden in Tray** so it boots quietly.

2. **Find where the app is installed.** Click the Start menu, find **Home
   Energy Manager**, right-click it and choose **Open file location**. If that
   opens a shortcut folder, right-click the shortcut and choose **Open file
   location** again. Click the address bar and copy the folder path. The
   program inside is `givenergy-local.exe`.

3. **Open the Startup folder.** Press **Windows key + R**, type
   `shell:startup` and press Enter.

4. **Make the batch file.** In that folder, right-click, choose **New → Text
   Document** and name it `Home Energy Manager 2.bat`. Make sure it ends in
   `.bat`, not `.bat.txt` (in File Explorer choose **View → Show → File name
   extensions**). Right-click it, choose **Edit** and paste this, replacing the
   path on the last line with the folder from step 2:

   ```bat
   @echo off
   set GIVENERGY_LOCAL_CONFIG_DIR=%USERPROFILE%\.givenergy-local-2
   start "" "C:\path\from\step2\givenergy-local.exe"
   ```

   The first line after `@echo off` is the second copy's settings folder. HEM
   creates it on first start. If you already run a second copy by hand with a
   different settings folder, use that folder here instead so your settings and
   history carry on.

5. **Start the second copy once to set it up.** Double-click the batch file. A
   black window flashes and the app opens. Enter the second inverter's address
   in **Settings → Inverter**, then go to **Settings → App**, set **HTTP Port**
   to `7338` and save. This setting stays with the second copy's folder, so it
   is only needed once. Close the app from the tray icon or the window.

6. **Leave Start on Login alone in the second copy.** That switch belongs to
   Windows, not to the settings folder, so changing it in the second copy
   changes it for both.

7. **Restart Windows and check.** Both copies should start. Open
   `http://localhost:7337` for the first and `http://localhost:7338` for the
   second. From a phone or tablet, use the PC's IP address instead of
   `localhost`, as in [I can't access the dashboard from my phone or tablet](#i-cant-access-the-dashboard-from-my-phone-or-tablet).

If the second copy doesn't appear, open `shell:startup` again and double-click
the batch file to see what it says. A wrong path in step 4 or a port that two
copies share are the usual causes. For the same thing on Linux and macOS, see
[Running Multiple Instances](INSTALL.md#running-multiple-instances) in
INSTALL.md.

---

### My Gen 1 battery drains past its Minimum SOC

Some Gen 1 inverters on the original 4xx firmware ignore Minimum SOC and keep discharging down to their Battery Cutoff, usually 4%. Use the **Battery Cutoff** setting on the Control page, directly under Minimum SOC. Set it to the lowest SOC you want the battery to reach and the inverter stops discharging there in every mode, exports included. Charging isn't affected. HEM won't set it below 4%.

**Please don't update the inverter firmware to fix this**, even if it's offered. GivEnergy has shut down, so if an update goes wrong there's nobody left to help recover the inverter.

### What's the difference between Minimum SOC and Battery Cutoff?

Minimum SOC is how far the battery runs down while the grid is up. The Battery Cutoff is how far it's allowed to go once the grid fails and EPS takes over, so the gap between the two is what's kept back for a power cut. With Minimum SOC at 20% and the cutoff at 4%, everyday use stops at 20% and a power cut can use the battery down to 4%.

Both are on the Control page for single-phase inverters with a battery. Keep the cutoff at or below Minimum SOC; HEM warns if it's above, because then nothing is kept back. Three-phase inverters and the Gateway don't show the cutoff yet.

### Something else?

Open an issue on [GitHub](https://github.com/psylsph/home-energy-manager/issues) and we'll help you out.
