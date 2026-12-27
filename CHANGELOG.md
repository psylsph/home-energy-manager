# Changelog

All notable changes to this project will be documented in this file.

## [1.36.0] - 2026-12-27

### Added

- **HEM now records each battery behind a Gateway separately.** With more than one All-in-One, history only kept the average of their charge levels, which could hide one battery running down faster than the other. HEM now also saves each one's percentage and power every minute from this version on. The figures are in the history database for anyone doing their own analysis; they aren't on the History page yet.

## [1.35.2] - 2026-12-18

### Fixed

- **HEM no longer hammers the dongle when a reading stays garbled.** If a setting on the inverter kept reading back as nonsense, HEM re-read it back-to-back without pausing. It now tries a few times and then goes back to its normal polling interval, while real changes, like an EV charger pushing the house past its usual peak, still show within seconds.
- **A garbled three-phase battery cutoff no longer looks like a real setting.** A corrupted read could turn into a normal-looking percentage. HEM now ignores it and keeps the last good value, or shows nothing until it has one.

## [1.35.1] - 2026-12-17

### Fixed

- **Cosy windows still charge if HEM loses the inverter.** Between cheap windows HEM now sets the next one on the inverter with charging already switched on, so if the network drops or HEM stops, the battery still charges in that window by itself. Switching Cosy off takes the window back out again. (#554)

## [1.35.0] - 2026-12-17

### Removed

- **No more Intel Mac download.** v1.34.0 is the last release with one, and it stays available. On an Intel Mac, run HEM in Docker instead; the install guide's Intel Macs section lists the other options.

## [1.34.0] - 2026-12-16

### Added

- **Battery Cutoff on every single-phase inverter with a battery.** The Control page now shows the Battery Cutoff on all single-phase models, not just Gen 1 on 4xx firmware. It sets how low the battery can go in a power cut once EPS takes over, while Minimum SOC still applies with the grid up, and HEM warns if the cutoff is set above Minimum SOC because then nothing is kept back for a power cut. Three-phase inverters and the Gateway don't show it yet. (#542)

## [1.33.0] - 2026-12-16

### Fixed

- **Exports stop at Minimum SOC on Gen 1 inverters that ignore it.** On a Gen 1 running the original 4xx firmware, a Timed Export, Export Once or Saving Session export no longer runs the battery down to the Battery Cutoff. HEM ends it at Minimum SOC or the Battery Cutoff, whichever is higher, and puts the inverter back in Eco until the next export window.
- **Forecasts on those inverters drain to the Battery Cutoff.** The Forecast page, the Planner and the battery runtime on the Status page now show the battery running down to the Battery Cutoff, where it really stops, and say Battery Cutoff rather than reserve.

## [1.32.0] - 2026-12-13

### Added

- **A Battery Cutoff setting for Gen 1 inverters that ignore Minimum SOC.** On a Gen 1 running the original 4xx firmware, the battery drains straight past Minimum SOC because the inverter only stops at its Battery Cutoff. On those inverters the Control page now shows a Battery Cutoff setting just under Minimum SOC, so you can choose where the battery stops without the GivEnergy app. It can't be set below 4%, and it stays hidden on every other inverter.

### Fixed

- **Battery calibration won't start when it could never finish.** If the inverter's Battery Cutoff is above 10%, the calibration cycle can't empty the battery, so it now explains this and asks you to lower the cutoff first instead of exporting for a day and giving up.

## [1.31.0] - 2026-12-11

### Fixed

- **Pausing the battery no longer charges it.** On inverters with the native discharge pause, the Load Discharge Limiter now stops discharge without raising the minimum SOC, so the slow trickle into the battery while it is meant to be held stops. Older models hold the battery at its current SOC instead of 100%. The temperature limiter pauses the same way, and so does the dashboard Pause button on inverters with the native pause; there it stays on until you press Resume, even across a restart. Turning the limiter off releases the pause at once, and HEM no longer shows its own pause as your Timed Discharge. (#529)
- **The Intelligent Octopus Go hold and the Charge Cap share the same pause.** On every inverter with the native pause, not just the All-in-Ones, the smart-charge hold now stops discharge without raising the minimum SOC, and so does choosing Eco Paused through the API. The Charge Cap and a discharge pause now run side by side: when the hold ends or you press Resume, the cap carries on stopping the battery charging.

## [1.30.2] - 2026-12-07

### Changed

- **The libraries used to build and test HEM are up to date.** Routine patch updates to the build toolchain and one supporting library; nothing changes in the app itself.

## [1.30.1] - 2026-12-06

### Fixed

- **Invalid heating base temperatures are now rejected clearly.** Forecast settings no longer silently ignore a non-numeric heating base temperature; the save reports the problem instead.

## [1.30.0] - 2026-12-05

### Added

- **The house-use prediction can now follow the weather.** With Temperature Correction on in the Forecast page's Plan Settings, HEM learns how much each hour's use rises as the outdoor temperature falls, then adjusts the coming days when the forecast is colder or milder than the last few weeks. It needs a week of paired usage and weather history, and shows the fitted figure so you can see what it learned. Off by default. (#528)

## [1.29.4] - 2026-12-04

### Fixed

- **A Cosy slot ending during another controller's export no longer cuts it short.** HEM's Cosy exit still switches charging off and preloads the next cheap slot, but leaves another controller's running or imminent export alone instead of restoring Eco over it. The preloaded slot is also read back, so a portal or cloud restore that puts an old cheap slot back is noticed and written again.

## [1.29.3] - 2026-12-03

### Changed

- **The libraries HEM bundles are up to date with their security fixes.** React Router and the cookie crate are on patched versions, and the tools used to build HEM no longer pull the flagged minimatch and cross-spawn releases.

## [1.29.2] - 2026-12-03

### Fixed

- **The Auto Winter thresholds message no longer fills the log.** After upgrading from a version with the old 8/12 °C thresholds, the Logs page repeated "thresholds from an older version are now 2/3 °C" over and over until settings were next saved. It now appears once each time HEM starts.

## [1.29.1] - 2026-12-02

### Fixed

- **Temperatures below freezing now show up.** An inverter or battery in a cold garage or outbuilding used to freeze its temperature at the last warm reading as soon as it dropped below 0 °C. Inverter, battery and individual cell temperatures now read correctly below zero.
- **Three-phase battery current is no longer ten times too high.** The battery current on three-phase inverters now matches what the battery is actually doing. Earlier history keeps the old, too-high values.
- **The three-phase Grid Export Limit now shows the real limit.** The Inverter page read the wrong setting, so a limit set in the GivEnergy app could show as "No Limit Set" or as a tiny figure such as 0.10 kW. It now shows the limit the inverter is actually applying.
- **Setting a three-phase export limit through the API is now refused.** It used to send a value in the wrong units to a register that isn't the export limit and still report success. The limit the inverter is applying is shown on the Inverter page; changing it from HEM isn't supported on three-phase yet.
- **Large inverters no longer have real readings thrown away.** 15 kW and 20 kW three-phase models, the AC three-phase range and the 11 kW All-in-One Hybrid were treated as 6 kW units, so genuine solar peaks and inverter or backup output above that could be rejected as corrupt.

## [1.29.0] - 2026-11-30

### Fixed

- **The battery runtime no longer follows the clock on AC-coupled inverters.** On some AC-coupled, Gen 1 and Gen 2 inverters HEM mistook an unused register for a second charge slot, so the Status page said "Lasts until the 19:27 charge" at 19:27, every minute, and the mode read "Eco (Charging)" while the battery was discharging. HEM now uses only the charge and discharge slots your model really has, the same ones GivTCP shows, so the runtime, the mode and the forecasts all agree with what the inverter is doing. (#519)
- **All-in-Ones and newer Gen 3s no longer show a phantom all-day charge.** When one read of the extended schedule failed, an unused register could stand in for charge slot 2 for a moment. HEM now keeps the slot it last read instead.

### Changed

- **AC-coupled and Gen 1 inverters get their second discharge slot.** The Control page, Timed Export and Saving Sessions now offer discharge slot 2 on these models, as GivTCP does, and clearing a schedule empties both slots.
- **Gen 3 inverters on early firmware (ARM 302 or older) show the schedule they really have:** one charge slot and two discharge slots, and a charge target you saved before the update keeps applying. The "Older Gen3 Firmware" warning is gone, because HEM no longer reads the extended schedule that firmware doesn't have.
- **Polar inverters show one charge slot,** as GivTCP does.

### Added

- **A Gateway's own schedule is shown on the Control page.** When more than one All-in-One runs in parallel behind a Gateway, a read-only Gateway Schedule section lists the charge and discharge slots the Gateway holds. They're the Gateway's own copy, so HEM doesn't offer to change them or use them in its forecasts.

## [1.28.1] - 2026-11-29

### Fixed

- **A new Octopus API key works straight away.** After you replace your Octopus API key or account number in Settings, the Octopus page, Saving Sessions and smart-charge dispatches all check again with the new details at once, instead of showing the old key's error until you restart HEM. (#518)

## [1.28.0] - 2026-11-29

### Changed

- **The Power chart fills big screens.** On a landscape laptop or monitor the Power Flow chart now grows to fill the window and the page uses more of the width, so it works as an at-a-glance display. Phones and the standard desktop window look the same as before.

## [1.27.1] - 2026-11-28

### Fixed

- **HEM no longer undoes another app's export setup.** If Axle or another service gets your inverter ready for an export just before one of yours, HEM now leaves it alone and still starts its own export on time, instead of switching back to Eco and letting the battery run the house until then. If the clash has stopped a charge, HEM sends you an alert so you can sort it out. (#501)

## [1.27.0] - 2026-11-27

### Changed

- **Auto Winter Mode now warms a cold battery with short charges.** When the battery drops below your Cold Threshold, HEM charges it for 30 minutes at a time, one after another, until it has warmed back to the Recovery Threshold, much like GivEnergy Cloud's own winter mode. It borrows charge slot 1 for each charge and puts your slot back when it finishes, even across a restart. If you change slot 1 yourself in the meantime, your new setting is the one it puts back. It stays out of the way of Force Charge, a calibration, a smart-charge top-up, Cosy, Agile and Adaptive Charge, and of a charge window of yours that is already running. It isn't available on three-phase inverters yet. (#515)
- **The Auto Winter Target SOC setting is gone.** Charges now stop at your normal charge target, the same place your own charging would. The new defaults are 2 °C to start and 3 °C to stop, and the sliders run from 2 to 10 °C. If you were still on the old 8 °C and 12 °C defaults, you move to the new ones automatically; any other values you chose are kept, brought inside the new ranges.

### Fixed

- **Auto Winter Mode no longer leaves your charge target lowered.** It used to set the charge target to its own Target SOC while the battery was cold, so a cold night could stop your cheap-rate charge at 20%. It no longer touches the charge target at all, and a target it set before this update is put back once.
- **A repeating warning no longer pushes everything else out of the Logs page.** An alert waiting out its cooldown, such as a cold-battery warning, was written to the log on every poll, crowding out the lines that explained what happened.

## [1.26.0] - 2026-11-25

### Added

- **Houses with two inverters can show the whole house.** If no single inverter sees everything, such as an All-in-One behind a Gateway beside an AC-coupled inverter that carries the solar meter, run a second copy of the app on the other inverter and enter its address under Settings → Inverter Connection → Second HEM Address. The main app then adds the other unit's solar to its own and takes grid and import/export from it, so solar, grid and home power add up for the whole house. Battery level, schedules and every control stay with the inverter the main app steers, and the other unit is only ever read. If the second app stops answering, the figures fall back to the main inverter's own and the settings page says why. The field is shown only in Developer Mode for now. (#456)

## [1.25.0] - 2026-11-25

### Added

- **Spread Charge now lowers the charge limit for you.** With Spread Charge switched on in Plan Settings, an applied plan (the Apply button or Auto-Apply) charges across the whole cheap window at the lower rate the Planner advised, so the battery fills near the end of the window instead of in the first hour. HEM lowers your charge limit only once the charge is actually running, and puts it back when the window ends, even if HEM was restarted in between. It puts the limit back early if Force Charge, a smart-charge top-up, a calibration or Adaptive Charge needs full power, and leaves it alone if you change the limit yourself. The Control page says when the limit returns, and if HEM can't put it back after fifteen minutes you get a notification saying what to set by hand. (#508)

### Changed

- **The Planner card only promises a slower charge when it can deliver one.** Where HEM can't lower the limit for a plan, such as on a Gateway or while Adaptive Charge is in charge of it, the card now says the plan charges at full power instead of describing a spread that won't happen.

## [1.24.1] - 2026-11-24

### Fixed

- **Gateway lifetime totals show real figures.** On a Gateway, the lifetime import, export, charge and discharge totals read 0 because HEM decoded the wrong register layout. They now show the real values, and each All-in-One's serial number appears on the Inverter page. The Gateway card no longer shows a "V1" or "V2" badge, because there is only one layout.

## [1.24.0] - 2026-11-24

### Added

- **Planned charges now say how far they got.** When the Planner charges to a target and holds it, HEM now logs the level the battery had reached when the cheap period ended. With Auto-Apply on and notifications set up, it sends you the same message, so you can see that a plan reached 65% without digging through the charts. If the battery ends well short of its target, the message says so and shows the target the inverter was reporting. Your own charge schedules are never reported on. (#507)

## [1.23.3] - 2026-11-23

### Changed

- **Spread Charge finishes closer to the end of the cheap period.** When the charge is to 90% or lower, the suggested rate now aims to finish about 90% of the way through the window instead of 80%, so a 13:00–16:00 charge to 80% finishes around 15:40 rather than 15:20. Charges above 90% keep the earlier finish, because the battery slows down as it nears full. (#483)

## [1.23.2] - 2026-11-23

### Fixed

- **The Planner keeps planning when your internet drops.** Once the solar forecast was more than six hours old, the Planner stopped planning altogether, so the inverter kept repeating its last charge slot and, with Plan Every Cheap Window on, your other cheap periods went uncharged. It now plans as if there's no sun until a fresh forecast arrives, so it never comes up short, and it holds off on export advice until then. HEM also tries again 15 minutes after a failed forecast fetch instead of three hours, so it catches up soon after your connection comes back. (#483)

## [1.23.1] - 2026-11-22

### Changed

- **Long runs of heavy house load no longer count as car charging.** With the car charging estimate on, home load now has to stay above your threshold for twenty minutes, not three, before it's treated as the car. An oven, kettle and shower together, or a heat pump with the immersion on, now stays in Home, so the car's share of the day comes out right. History, Today, the reports and the forecast re-work past days the same way. The Car Charging Started notification waits twenty minutes too when it's estimating; with a GivEnergy charger that HEM reads, it still goes out after three.

## [1.23.0] - 2026-11-22

### Added

- **A health check for monitoring tools.** If you run HEM headless, point Uptime Kuma, a cron job or your own script at `/api/health`. It tells you whether HEM is connected and reading the inverter, still polling, and still saving history, plus whether backups, disk space, notifications, weather, the solar forecast and Octopus are keeping up. It answers 503 when something core has stopped. See INSTALL.md to set it up, and HEALTH.md if you're writing your own client or status display.

### Fixed

- **A database hiccup no longer wipes your backup history.** If HEM couldn't read its backup record when it started, it treated it as empty: the next backup saved over it, losing when the last good backup ran. HEM now tries the read again and never saves over a record it hasn't read, and a restart during a backup outage no longer sends a second "backup failed" alert.

## [1.22.1] - 2026-11-21

### Fixed

- **One odd reading from the dongle no longer switches the inverter back to Eco.** Outside an export window, HEM now waits for a second matching reading before stepping in. A single bad reading, ten minutes before a booked export, had stopped a running charge slot early and set the battery discharging into the house. When HEM does step in, the log now says exactly what the inverter reported.

## [1.22.0] - 2026-11-20

### Added

- **A notification when an export finishes.** Turn on Export Finished in Settings → Notifications and HEM tells you, once an export ends, how far the battery went down (for example 82% → 24%, about 5.4 kWh) and how much went to the grid, however the export started: Export Once, Timed Export, Force Discharge or the GivEnergy app. Saving Session exports keep their own messages, which now carry the same figures (#499).

### Fixed

- **The Spread Charge line agrees with the plan's own time.** On a plan that keeps a minimum charge, "instead of …" now names the same full-power finish as the card's Time, and with no charge rating read from the inverter yet the card says so rather than showing nothing. The ⓘ now matches what the card says while Adaptive Charge sets the limit.

## [1.21.1] - 2026-11-20

### Fixed

- **Two Energy Flow display switches stay as you set them.** Home Excludes Car Charging and Show Node Status Words in Settings → Panel Controls are now saved with your other settings, so updating HEM, clearing the browser's data or opening HEM from another device no longer puts them back to their defaults. If you'd changed either one, set it once more after this update (#498).

## [1.21.0] - 2026-11-19

### Added

- **The Planner can show a gentler charge rate.** Turn on Spread Charge Across Window in Plan Settings and the plan card says what rate would deliver the same charge more slowly, finishing about 80% of the way through the cheap period instead of in a hard burst at the start, with the time it would finish. For now it's advice only, so you can check the numbers on real nights: Apply and the automatic plan still charge at full power. Short windows, charges that already fill most of the window, and sunny windows where a lower limit would leave the battery lower later keep full power, and the card says why.

## [1.20.2] - 2026-11-19

### Added

- **A guide to opening HEM over HTTPS with Tailscale.** INSTALL.md now walks through giving HEM a proper `https://` address on your tailnet, for the desktop app, headless, Docker and Proxmox installs, including keeping it working after a restart. The README's Tailscale Funnel note has moved there, with a clearer warning that Funnel puts HEM on the public internet with no login.

### Changed

- **Updated libraries.** The desktop shell, database, web and build libraries are on their latest releases. Nothing should look or behave differently.

## [1.20.1] - 2026-11-18

### Changed

- **The battery runtime line reads more naturally.** "Empty tonight about 19:00" now says "Empty tonight at about 19:00", a range reads "Empty tonight between 21:30 and 23:00", and a busy evening "Empty tonight at 21:30 or later, charge at 23:30"; "Full" and "Lasts until solar" say "at about" too. The ⓘ for a busy evening before solar no longer talks about a charge, and the pause explanation reads properly.

### Fixed

- **The Agile price summary compares against your own tariff.** On the Control page, "Earns …p/kWh vs Standard Export", "Saves …p/kWh vs Standard Rate" and the estimated daily saving used a 15p export and 28.5p import default for anyone who typed their rates into Settings; they now use your saved rates, at each half-hour's own price on a time-of-day tariff (#485).

## [1.20.0] - 2026-11-18

### Added

- **The Next Charge card says when the Planner is about to change the slot.** A line under the card, "Planner updates at 21:30" (or "tomorrow at 01:30"), shows when auto-apply or the nightly refresh will rewrite charge slot 1 for the next cheap period, and hovering it names the period. The card's own window is still what the inverter holds; the line goes once the write has run.

### Changed

- **The Next Charge card says "Tomorrow" when the next window starts after midnight.** At five past five, "13:00–16:00" used to look like it should say tonight's 22:00; it now reads "Next Charge · Tomorrow", the same for exports and discharges.

## [1.19.1] - 2026-11-18

### Changed

- **The battery runtime line gives a range when it isn't sure.** "Empty tonight 21:30–23:00" when a busy and a quiet evening disagree, "Empty tonight about 22:00" when they agree, and "Empty 21:30 or later" when a quiet day wouldn't empty it at all. Predicted times no longer say "at", and "Full" now reads "Full about 04:00".

### Fixed

- **"Lasts until the 23:30 charge" no longer hides a busy evening that would run out first.** When a heavier evening than usual (more use, less sun) would empty the battery before the charge, the line now says so, "Empty tonight 21:30 or later, charge 23:30", with dots for how close a call it is.
- **A smart-charge top-up shows when it really starts.** The runtime line used to give the start of the hour the dispatch falls in (a 00:20 charge read as 00:00); a charge now shows its own start time.

## [1.19.0] - 2026-11-17

### Added

- **Exports now keep enough in the battery for the house.** Whatever the forecast says, an export (the Planner's advice, Export Once and Saving Sessions) stops where a busy evening would still be covered until the next cheap import window, with a margin on top (larger while HEM has little consumption history). An export booked with a lower floor is raised when it starts, and skipped if the battery is already at or below that level; the notification says why. If HEM can't work it out, your own floor stands.

## [1.18.1] - 2026-11-17

### Fixed

- **Battery forecasts now treat one point above your reserve as the reserve.** A cold battery often stops discharging a point early (5% on a 4% reserve), so the Forecast page's projections, the Planner and the battery runtime were all draining it a point further, and a little later, than the inverter really does. They now stop one point above the reserve, and a battery sitting there reads "At Reserve". Nothing HEM writes to the inverter changes, and a reserve of 100 (HEM's discharge pause) is untouched.

## [1.18.0] - 2026-11-17

### Added

- **HEM now spots a dongle factory reset and offers to put your schedule back.** A crashed dongle can reset the inverter to factory defaults and silently wipe the charge and discharge schedule. HEM keeps the last schedule it saw, and if the connection drops and comes back with that schedule gone, it tells you (a banner on Control, plus a notification) and restores it when you press Restore Schedule. It never changes anything on its own, and the new Inverter Schedule Reset alert can be switched off in Notifications.
- **A Dongle Security section in Settings.** A short checklist for the Wi-Fi dongle: change its Wi-Fi password and web login, put the inverter on its own network, and don't port-scan it. HEM only ever talks to the inverter's normal port and never probes the dongle's others.

## [1.17.6] - 2026-11-16

### Fixed

- **Battery runtime no longer says "Lasts until solar" while the battery is draining.** The estimate counted the sun right now but not how much the house was using right now, so a heavy morning load looked like solar refilling the battery. It now counts both for the rest of the hour, and a battery that is discharging is never shown as being topped up.
- **The runtime line never shows a time that has already passed.** A refill starting now could round back to a half hour that was gone, and the answer stayed on screen for minutes. Times now round forward, and the answer is refreshed as soon as its time goes by or the battery switches between charging and discharging.

## [1.17.5] - 2026-11-16

### Changed

- **The inverter's own battery calibration is now the normal option.** Control now has a Battery Calibration section on every single-phase low-voltage model, outside developer mode, with Start, Charge Only and Stop. HEM's own calibration cycle moves to developer mode, and a cycle already running still shows its progress and Cancel everywhere.

### Fixed

- **Battery calibration is no longer hidden from Gen 1 and Gen 2 batteries.** HEM hid the button for any battery reporting firmware 3000 or above, but GivEnergy's Gen 1 and Gen 2 batteries use that range, so most of them lost it, and AC-coupled and Gen 3 systems lost it whenever the battery read failed. The warning no longer says a run can't be cancelled.
- **Calibration refuses to start while something else is using the battery.** Start and Charge Only now wait for Force Charge or Discharge, a pause, a safety limiter, the dispatch hold, a Cosy or Agile slot or a Timed Export window to finish, and for HEM's own cycle.

## [1.17.4] - 2026-11-16

### Fixed

- **A CT meter that missed the first check now turns up without a restart.** HEM looked for your meters once when it connected, so one that was slow to answer stayed hidden until the next reconnect, and a solar-array meter going missing made solar fall back to the inverter's own figures. HEM now keeps looking, every couple of minutes for any meter you've named or set up as a solar array, and shows a "Not responding" card on the Meters page for one it can't read instead of letting it vanish.

## [1.17.3] - 2026-11-15

### Changed

- **Dongle Web Page sits above Inverter Reboot.** In Developer Controls on the Control page, the link to the WiFi dongle's own page now comes before the reboot button.

### Fixed

- **"Below Reserve" shows as soon as the battery drops under its reserve.** A battery one point under its reserve, such as 3% against a 4% reserve, used to read "At Reserve"; it now reads "Below Reserve". The house view still only flashes from two points under.
- **"At Reserve" and "Below Reserve" are capitalised again.** 1.17.2 changed them to "At reserve" and "Below reserve".

## [1.17.2] - 2026-11-15

### Changed

- **The house view warns when the battery is below its reserve.** The battery in the house picture and the Battery Level card's percentage and level bars flash while the charge is two or more points under the reserve, whatever your alert settings. They stop once it's charging back up, and stay still if your device is set to reduce motion.
- **The battery runtime says when it's below the reserve.** With Show Battery Runtime on, the Battery Level card now reads "Below reserve" when the charge has dropped under the reserve, such as after a power cut, and "At reserve" when it's there.

### Fixed

- **Minimum SOC and the Inverter Active Power Limit wait for the inverter.** Saving either now keeps "Applying…" up until the inverter confirms the new value, like the charge and discharge limits, instead of the notice only flashing up. If it never confirms you're told, and the slider shows the inverter's real setting.
- **The Planner no longer says Applied when the inverter didn't confirm.** If the charge slot isn't confirmed in time, Apply now says so and offers to retry, rather than showing Applied ✓.
- **A short burst of house load no longer counts as car charging.** With the car charging estimate on, the load now has to stay above your threshold for three minutes or more before it's treated as the car, so a minute of oven, kettle and shower together stays in Home. History, Today, the reports and the forecast all re-work past days the same way.
- **One save's success no longer hides another's error.** On the Control page, a Minimum SOC or limit change that went through could clear the warning that a different one hadn't been confirmed.

## [1.17.1] - 2026-11-15

### Changed

- **Show Battery Runtime is now one setting for every browser and device.** It used to be remembered separately by each browser, so turning it on in the app left it off on your phone. It's now saved with your other settings — if you turned it on in 1.17.0, turn it on once more in Settings → Panel Controls.
- **The battery runtime notices when the sun beats the forecast.** On a sunny morning with a dull forecast, the Battery Level card now uses the sunshine you're actually getting for the rest of the hour, so it can give a time instead of nothing.
- **The SOC line is easier to read.** Battery charge on the History, Battery and Power charts is now a lighter violet that stands out on the dark theme. (#476)

### Fixed

- **The house view shows the battery mode as active.** The mode in the top pill, such as Eco, is now green like On Grid while it's running, instead of grey as if it were off. The grid state is shown by its colour alone. (#476)
- **The Battery Level card no longer goes blank when it can't give a time.** With Show Battery Runtime on, it now says "Unable to calculate" (with the reason behind the ⓘ) or "Discharge paused" instead of showing nothing.
- **Settings switches saved to your settings can't end up out of step.** Clicking Show Battery Runtime or Show Car Charging Slots twice quickly, or while the page was still loading, could leave the switch showing one thing and the saved setting another.

## [1.17.0] - 2026-11-14

### Added

- **See how long the battery will last.** Turn on Show Battery Runtime in Settings → Panel Controls and the house view's Battery Level card says when the battery will reach its reserve, such as "Empty tomorrow at 05:30", worked out from your usage and the solar forecast. One to three dots show how sure it is, and the ⓘ next to them explains the range. When a charge slot or the sun will top it up first it says so instead, and while it charges it says when it'll be full. (#472)
- **Your car's planned charges on the Status page.** With an Octopus account set up, turn on Show Car Charging Slots in Settings → Panel Controls and the Next Charge card shows when Intelligent Octopus Go will next charge the car, or until when it's charging now. It works with the battery hold on or off, and showing the slots never changes what HEM does with the battery. (#474)
- **Name your CT meters.** A new Meters section in Settings lets you call each clamp something like "Mains In" or "Solar Main Roof". The names appear on the Meters page and in the meter pickers, with the address still shown underneath. (#473)

### Changed

- **Sunlight reads as a word.** The house view's weather corner now says Weak, Low, Moderate, Strong or Intense instead of a figure in W/m², with the exact reading still there on hover. Temperatures also lose the gap before °C. (#475)
- **Read-only links keep more out of reach.** A `?RO` link now hides the Octopus page as well as Control and Settings, and typing one of their addresses goes back to Status. The Planner stays visible for its forecast, but without Apply or Plan Settings, and links to the hidden pages become plain text. (#471)
- **The Status page fits the desktop window with Today shown.** The Today card loses its separate heading (its bars already say Today), so nothing scrolls in either view.
- **The Planner's current-schedule line counts Timed Export.** The "with current schedule" projection now includes your HEM Timed Export windows, so it shows the export coming even while the inverter waits in Eco.

### Fixed

- **The Planner and Status say when a charge-slot hold ends.** The Planner card now reads "then hold until 05:30", and once the battery reaches its target the house view shows Holding Until with the slot's end instead of the charge window. (#470)

## [1.16.1] - 2026-11-13

### Fixed

- **The Planner no longer calls every charge "overnight".** On a tariff like Cosy the next cheap period can be in the afternoon, but the Planner still said "Overnight charge — Tonight". It now says "Cheap-period charge" with Today, Tonight or Tomorrow chosen from when the window actually starts, and the chart caption and help text no longer assume the charge is overnight. (#468)
- **Octopus's new API address is used.** Octopus has moved its API to `api.oegb-kraken.energy`; the account, consumption, tariff and Agile rates calls, the sign-in and the car dispatch checks now use it. The old address still works, so nothing was broken. Saving Sessions stays on its current address. (#469)

## [1.16.0] - 2026-11-12

### Added

- **The Planner can plan a charge before every cheap period, not just the cheapest.** On a tariff with several cheap periods at the same price, such as Cosy, turn on Plan Every Cheap Window in Plan Settings. Each charge then only has to keep your minimum until the next cheap period, so a sunny day can plan a morning charge and skip the afternoon one, and the automatic plan runs before each period. It's off by default, and only appears on a tariff with more than one cheap period. (#453)

### Fixed

- **The nightly plan refresh no longer plans Intelligent Octopus Go twice.** It planned at 23:00 and then again at midnight, part way through the charge. A cheap period starting just after midnight is no longer planned again once the date changes, either.
- **The Control page says when it can't read the battery pause on the AC-coupled and All-in-One inverters.** If HEM keeps failing to read the pause from these inverters, the Charge Cap and Timed Discharge now say the pause can't be read, instead of showing the last state as if it were current. A single missed read also no longer makes an All-in-One's pause, EPS or export priority briefly show as off. (#433)

## [1.15.0] - 2026-11-11

### Added

- **A What's New button next to View Release.** When a new version is available, the banner and Settings → About now link straight to the changelog, so you can see what changed before you update. View Release stays for the installers. (#460)

## [1.14.1] - 2026-11-11

### Fixed

- **The EV charger no longer says Charging when nothing is flowing.** The Status page called the charger Charging whenever it reported a charging state, even at 0 W with no cable plugged in, as some charger bridges do. It now says Charging only while power is actually flowing to the car, so the label always agrees with the line on the diagram, in both the orbit and the house view. (#458)

## [1.14.0] - 2026-11-10

### Added

- **The overnight charge follows Octopus when it moves the car's smart charge.** With auto-apply or the nightly refresh on, HEM re-plans charge slot 1 whenever Octopus moves, adds or drops a smart charge after tonight's plan was written, before the cheap window starts or while it runs. It only rewrites the slot when the charge changes by 15 minutes or more, waits for a top-up during a smart charge to finish, leaves a slot you've changed yourself alone, and auto-apply tells you what it changed.

### Fixed

- **The overnight charge isn't oversized when the cheap window starts mid-hour.** Planned at 23:05 for Intelligent Octopus Go's 23:30 window, the plan couldn't see the charge between 23:30 and midnight and asked for up to half an hour more. Auto-apply, the nightly refresh and the Planner now see the whole window.
- **Fewer "Couldn't check planned charges" errors.** Octopus fails about one planned-charge read in six for a moment; HEM now tries again once before giving up, so the Octopus page and the forecast stop reporting the car's charging as out of date for minutes at a time.

## [1.13.0] - 2026-11-10

### Added

- **The battery can top up during a smart charge.** On Intelligent Octopus Go, Octopus bills your whole home at the off-peak rate for every half-hour a smart charge touches, so the battery may as well charge then too. With Top Up the Battery During Smart Charges on (Octopus page, under the battery hold), HEM charges the battery from the grid for the length of the smart charge, up to 100% or your Charge Cap's level, then puts your own charge settings back when it ends. It leaves boosts alone and stands aside for Force Charge, a calibration, a running charge slot, Adaptive Charge, Cosy, Agile and the safety limiters. It stays off until you turn it on, and the page says what it is doing or why it isn't.
- **The Planner knows about the top-up.** The forecast plan counts the battery charging during smart charges when the top-up is on, so the projected state of charge matches what the inverter will do.

### Changed

- **Costs follow how Octopus bills smart charges.** Half-hours that a smart charge touches are priced at your tariff's off-peak import rate in History, the Consumption Report and the car's cost, including when you re-price past rows. The dispatch log is no longer trimmed after 35 days, so an old re-price still sees every smart charge.

## [1.12.0] - 2026-11-09

### Added

- **Home can leave the car out of its live reading.** A new switch in Settings → Panel Controls, Home Excludes Car Charging, shows the Status diagram's Home figure as the house alone: home power minus the car's charging, never below zero. It works from a charger HEM polls or from the car-charging estimate, applies to both the orbit and the house view, and stays off until you turn it on. The car keeps its own reading, and the flow lines and house cables are unchanged.
- **The car charging estimate shows the live voltage and power.** Settings → EV Charger now shows the grid voltage the rule uses and the charging power it works out at the current you entered, updating as you edit, so it is clear what a 32 A charger means on your supply.
- **The log shows what Octopus has planned.** HEM writes the planned smart charges on the first good check, then again whenever a charge moves or changes type, so a log shows straight away why the battery hold did or didn't start. The line stays quiet while the list is steady, and a finished charge dropping off is not a change.

### Fixed

- **The house view's cables meet their parts.** The EV cable now ends at the charge post instead of running underneath it, and the grid cable no longer crosses the Battery reading when the battery charges from the grid.

## [1.11.1] - 2026-11-09

### Changed

- **The Charge Cap says which state it's in.** Its card now labels the line under the switch as Current State, so the reading reads as a status rather than as another explanation of the cap.

## [1.11.0] - 2026-11-09

### Added

- **History remembers the rate each minute was recorded at.** Every History row now keeps the import rate, export rate and standing charge in force when it was recorded, so changing a tariff only affects costs from then on instead of rewriting last month. History, the Consumption Report and the car's cost all price from it. Rows recorded before this update keep following your current tariff until you re-price them.
- **Fix Past Costs.** Under Settings → Energy Tariffs you can re-price History from a date to apply the tariffs you last saved to everything since, for example to correct a typo in a rate. With an Octopus account, Fill Missing Rates from Octopus gives older rows the rates Octopus actually charged at the time.
- **Energy Tariffs can follow Octopus.** With an Octopus account connected, choose From Octopus (or Use My Octopus Rates) to fill in your import and export windows, their rates and the standing charge from what Octopus charges, kept up to date after each sync. It works for tariffs that repeat the same windows every day, such as fixed, Tracker, Go, Intelligent Go, Cosy, Flux and Economy 7. Agile stays manual and says why. Nothing changes until you choose it, it asks before replacing rates you typed, and you can go back to Manual at any time.
- **Gas rates in Energy Tariffs.** Enter a gas unit rate and standing charge, or let Octopus fill them in when your gas readings are in kWh. Nothing else uses them yet; the Octopus page still prices gas from the rates Octopus published.

### Changed

- **Saving a tariff changes costs from now on.** Energy Tariffs says so beside Save. Earlier costs keep the rates they were recorded with unless you re-price them.
- **The standing charge shown is the one in force that day.** The Consumption Report and History's cost totals now use the standing charge recorded on each day, not today's setting.

### Fixed

- **Intelligent Octopus Go's newer tariff is priced.** That product publishes a day rate and a night rate that HEM never downloaded, so its costs on the Octopus page were incomplete. HEM now downloads them and uses the product's 23:30 to 05:30 cheap hours.

## [1.10.1] - 2026-11-08

### Changed

- **The Charge Cap says when it can't see the inverter's pause.** On a Gen 1 with older firmware that can't report its pause setting, the cap used to read "Charging normally" and never start. It now says HEM can't read the pause, and a cap that is already holding says it can't let go yet.
- **Timed Discharge warns when its state may be out of date.** If HEM can't read the inverter's pause for a few minutes, the Timed Discharge section and its Battery Mode button now say what you see may be out of date, instead of showing the last known state as fact.

## [1.10.0] - 2026-11-08

### Added

- **Timed Discharge and the Charge Cap on more inverters.** Gen 1 (ARM firmware 187 and later), Gen 2, Gen 3 on any firmware and both AC Coupled models (ARM firmware 200 and later) now get the battery pause the way GivTCP offers it, so the Charge Cap appears for all of them and Timed Discharge for the Gen 2 and Gen 3. The Gen 1 and AC Coupled models can pause but take no timed window, so they get no Timed Discharge. Nothing changes until you switch one on.

### Changed

- **A pause that can't be read back is retried, not dropped.** If an inverter doesn't answer the pause read, HEM now tries again every few minutes instead of giving up, and keeps showing the last pause it saw. The Charge Cap on the oldest Gen 1 firmware (ARM 4xx), which can't be read back at all, is offered but never starts.

## [1.9.1] - 2026-11-08

### Changed

- **The Today bars read better in dark mode.** The text on the coloured bars is now the light text colour instead of black, on slightly deeper bar colours so it stays easy to read.

## [1.9.0] - 2026-11-08

### Added

- **Car charging is split out of your home use.** Set a Car Charging Threshold and charger current under Settings → EV Charger and HEM estimates the car from the load it already records. History, the Power page, the Today bars, the daily report and Telegram `/today` show Car Charging separately from Home, and the Planner leaves it out of the consumption forecast by the same rule. A GivEnergy EV charger that HEM reads still takes priority. It's off until you set a threshold, and changing it re-works your past history.
- **What the car cost.** The Consumption Report, History's Cost tab and the daily summary show the car's charging cost on its own, priced at the import rate when it drew from the grid and already included in Import Cost.
- **The Status diagram shows a charge post** whenever a Car Charging Threshold is set, lighting up while the car charges, even without a GivEnergy charger.
- **Car charging started and finished notifications.** An optional alert under Settings → Notifications sends the energy and duration when a charge ends. It starts after three minutes of charging and ends after ten without, so a pause between slots stays one charge.

### Changed

- **The threshold moved to Settings, and now means the car.** The "Leave Out Load Above" field on the Planner page is now Car Charging Threshold under Settings → EV Charger, and the Planner shows it read-only with a note on where to change it. If you had set it, the same value now also splits the car out of History, the Power page and the reports, and the forecast takes out the car's whole charge in any minute above it (the charger current at your grid voltage), not just the part above the threshold. Check the value suits your charger, and set the charger current if it isn't 32 A.
- **The Load Discharge Limiter's "runs in this app" note is now an ⓘ on its title.**
- **The line to the charge post is the EV colour** on both Status diagrams, not the home blue.

## [1.8.8] - 2026-11-07

### Fixed

- **Battery health history now follows a battery when it changes position.** Adding a second battery that takes over the master slot used to leave the first battery's history under the new one (#427). HEM now records each battery's serial with its days, so the history stays with the battery, including the days before this update. Anyone who already added a battery before updating can still use the FAQ steps to move the old days across.
- **The test-data script writes the new battery health layout,** so a history database it fills opens cleanly after updating.

## [1.8.7] - 2026-11-07

### Added

- **The connection-problem message now offers the dongle's own restart page.** After five failed connection attempts, if the dongle's web page answers, the message offers an Open Dongle Page button, where Device Management then Restart restarts just the dongle. The AC isolator power-cycle stays as the fallback, and the message says when the page isn't answering either. A new Dongle Web Page section in the Control page's Developer Controls opens the same page, and the ⓘ has the login to try.
- **The FAQ covers a dongle that can't be reached,** and a Linux window whose spinner or animations freeze, which is fixed by starting the app with `WEBKIT_DISABLE_COMPOSITING_MODE=1`.

### Fixed

- **The "can't reach the dongle" advice now appears while the app is already open.** It used to show only after a page reload, so a dongle that dropped while you were watching never got it.

### Changed

- **Export Once has a single ⓘ.** The note about the Stop Exporting at level is now part of the Export Once tip.
- **The Control page's two calibration sections are easier to tell apart.** The inverter's own routine is now titled Inverter Built-in Calibration and points to the Battery Calibration Cycle, which HEM runs and can cancel; the cycle's heading now matches the other sections.
- **The Today card's bars have slightly rounded corners again,** small enough not to clip the text in the end segments.

## [1.8.6] - 2026-11-07

### Added

- **The Planner page now points to where its cheap windows are set.** A line under the recommendation links to Settings → Energy Tariffs, so you can see that the Planner reads your import tariff windows from there.

## [1.8.5] - 2026-11-06

### Added

- **The Planner now warns when your charging mode will get in its way.** With Automatic Planning on, the Planner page and the Control page's Charging Mode section say if Cosy or Agile will overwrite the plan, or if Adaptive Charge will make it wait, and point you to Standard mode.
- **The Status page tells you when the planned charge won't run.** If Automatic Planning has set a charge slot but Timed Charge is off, a short note appears with a link to the Control page.

## [1.8.4] - 2026-11-06

### Fixed

- **A Saving Session export no longer leaves Minimum SOC raised.** On inverters without a per-slot floor, a booked export raises Minimum SOC for its window. It now keeps hold of that setting from the moment it raises it until it has put your value back, so the discharge floor guard and other bookings can see it. Switching the guard off, editing the slot mid-window or cancelling no longer strands the raised value, and waiting for another control to let go no longer uses up the restore attempts. If the restore does give up, you get one alert saying Minimum SOC was left raised.
- **The export-started alert quotes the floor the booking actually uses**, and the page says so if the inverter refuses to hold the floor after you lower it.
- **A refused "already signed up" Saving Session join is no longer reported as a failure,** even with auto-join switched off.

### Changed

- **The Today card's bars have square ends and clearer titles.** Round ends clipped the text in a short segment, and the bars are now titled Today's Energy In and Today's Energy Out.

## [1.8.3] - 2026-11-06

### Changed

- **The Today card's note on unmeasured solar is clearer.** On AC-coupled inverters and the All-in-Ones, the ⓘ now says solar from a separate PV system isn't measured by the inverter, so Home Use leaves out what that solar powers directly. It no longer assumes an All-in-One owner has a second PV system.

## [1.8.2] - 2026-11-06

### Fixed

- **The AIO Hybrid and the HV Gen3 hybrid now follow their charge schedule.** Both are single-phase inverters, but HEM was saving their slots to the registers the three-phase models use, so a slot looked saved and the battery never charged. Slots, target SOC, charge and discharge limits, Force Charge and Force Discharge, and the Planner's Apply now use the registers these inverters actually read. If you saved a schedule on either model before this update, save it once more, as the old writes never reached the inverter.
- **Timed Discharge and the Charge Cap now work on both models.** They were missing from the battery pause, so HEM wouldn't offer either on them. Both take the pause now, and the charge cap can hold them.

### Changed

- **The AIO Hybrid and the HV Gen3 hybrid show their charge and discharge power limit like the other hybrids**, and the Inverter Active Power Limit is offered again. Their Grid Export Limit has gone: single-phase models have no writable export limit, and the old row was setting a register the inverter ignores.

## [1.8.1] - 2026-11-05

### Changed

- **The house view's sky shows the sun, and only the sun.** After sunset the arc now moves on to the next day's sunrise and sunset instead of plotting the moon's rise and set, so its two times always mean daylight. The moon's pass read as an implausibly long day, and after dark at a Scottish latitude as a sunrise in the small hours.
- **The Today card explains missing solar only where it applies.** On AC-coupled inverters and the All-in-Ones, the note that a separate solar system isn't measured now sits behind the ⓘ instead of taking a line of its own.

## [1.8.0] - 2026-11-05

### Added

- **Today's statistics are now two balance bars.** Energy In (solar, grid import and battery out) and Energy Out (home use, grid export and battery in) share one scale, so any gap between them stays visible, and each segment shows its own name and value. A line underneath says how much of the day's solar stayed in the house and how much of the energy in came off the grid, and the ⓘ explains how Home Use is worked out. On the AC-coupled models and the All-in-Ones, which have no solar input of their own, it says the separate solar system isn't measured. The house view's cards are more compact so the Status page still fits without scrolling.

### Fixed

- **The Intelligent Octopus Go battery hold now works on an All-in-One behind a Gateway (#431).** It used to keep failing to pause the battery. It now pauses discharge only, so Force Charge and charge slots still charge during a smart charge, and it puts your own pause settings back afterwards. If the inverter won't take them back within 15 minutes, HEM sends an alert saying what to set them to and stops trying, instead of holding the battery for good. If the hold can't pause the battery at all, the Octopus page and an alert say so.
- **Pause, Force Discharge and Timed Discharge no longer queue silently during a smart charge.** They are refused with a reason while the hold is pausing the battery or putting its settings back, rather than being applied late, after the charge had ended. Cosy and Agile now say the hold is why they stood aside.
- **Charge Cap no longer leaves charging paused if the inverter's model code changes.** It now recognises its inverter by serial number, and it waits until the serial is known before it starts.
- **Energy Tariffs says the Planner uses its windows too.** The hint said they were only for the History page's costs.

## [1.7.2] - 2026-11-04

### Changed

- **Every setting is shown without opening an Advanced section (#435).** Refresh Interval and HTTP Port now sit at the bottom of Settings → App, so you no longer have to unfold anything to find them. The same goes for the listen address and allowed origins under Remote Access, and Chart Grid Lines under Panel Controls.

## [1.7.1] - 2026-11-04

### Added

- **Charge Cap: stop the battery charging above a level you choose (#426).** Turn it on under Battery and Power Controls on the Control page, pick where charging stops and where it starts again, and the surplus goes to export instead. Timed Charge, Force Charge and calibration still charge past it. It works on the All-in-Ones, the Gen3 hybrid on newer firmware and the AC Coupled (not yet the Mk2), and only while HEM is running. The battery shows the cap as a line, and HEM reminds you if it hasn't reached 100% for 30 days, so the cells still get balanced (you can change that in Settings → Notifications).

### Fixed

- **HEM no longer offers battery controls that don't work through a Gateway (#428).** A GivEnergy Gateway keeps its own copy of the charge schedule and battery settings and doesn't pass changes on to the AIO, so schedules, reserve, charge rates, Force Charge and the automations set through it never reached the battery. On a Gateway the Control page now says why and keeps Sync Clock, your automations wait until HEM is connected to the AIO again, and the Status page says the schedule isn't available rather than showing none. To control the battery, connect HEM to the AIO itself.

## [1.7.0] - 2026-11-02

### Added

- **See your Intelligent Octopus car charging on the Planner.** The Expected Home Use chart shows the car's planned charging as Car Charging bars, and the plan says when the next charge runs, how much energy Octopus plans and whether the battery is held through it. The note under House Consumption now also counts the car charging left out of your usage history using the record of charges Octopus ran.

## [1.6.0] - 2026-11-02

### Added

- **The forecast leaves Intelligent Octopus car charging out of your usage, even without a GivEnergy EV charger.** With the Octopus dispatch hold turned on, HEM now keeps a record of the car charges Octopus ran and takes their energy out of the usage history the forecast learns from. Once that record covers your whole usage history, about four weeks with the hold on, the forecast adds the car's planned charging in full, as it already does with a GivEnergy charger. Closing HEM for more than half an hour starts the four weeks again, since a charge could have run unseen.

## [1.5.0] - 2026-11-02

### Added

- **The forecast plans around Intelligent Octopus Go's car charging.** With the Octopus dispatch hold turned on, the forecast and the charge plan now know when Octopus has scheduled the car to charge. During a smart charge they keep the house off the battery, as the hold does, and a boost is counted as drawing from the battery. The car's energy is added to the forecast only where your usage history doesn't already include it: when the GivEnergy EV charger has been recording, or the part above your Leave Out Load Above setting on the Forecast page. The Forecast page says when the car charging is left out and why.

### Fixed

- **The Octopus page shows car charge energy as a positive figure.** Planned charges no longer show as "-3.6 kWh".
- **Fewer "Couldn't check planned charges" errors.** When Octopus briefly can't report the car's status, the dispatch hold keeps working from the last list of cars instead of stopping until the next successful check.

## [1.4.0] - 2026-11-01

### Added

- **See your inverter's AC output and conversion loss.** The Inverter page now shows how much power the inverter is putting out on the AC side and how much is lost converting from the battery and panels. This explains why the battery figure is always a little higher than home plus grid, especially at low power.

### Fixed

- **Correct grid readings when HEM is connected to a Gateway.** Grid power now comes from the Gateway's own grid meter instead of being worked out from the other readings, so it no longer shows small exports or imports that aren't happening, and AC-coupled solar from another inverter no longer throws it off.

## [1.3.0] - 2026-11-01

### Added

- **The sun and moon on the house view.** With weather turned on, a strip above the house shows today's sunrise and sunset with the sun moving along an arc between them. After dark it shows the moon's path through the night, from when it rises (or sunset) to when it sets (or sunrise), with the moon drawn in its current phase. Everything is worked out from your weather location, with no extra internet requests.

### Changed

- **The carbon intensity line shows just the current figure.** The "lowest later" time that appeared beside it in 1.2.0 has been removed to keep the corner tidy.
- **A more modern look for the house.** The window frames and roof edging are grey instead of white.
- **More room at the top of the screen on phones**, so the connection details are clear of the edge that iOS dims.
- **Tidier layout on the house view.** The weather icon lines up with the temperature, and the EV charger reading sits lower and further left, away from the weather and clear of the roof.

### Fixed

- **The house view no longer jumps when a weather update fails.** The sun and moon strip stays in place even when the latest weather reading is out of date.

## [1.2.0] - 2026-11-01

### Added

- **Grid carbon intensity on the house view.** With weather turned on and a GB postcode set, the house view shows how much carbon your region's grid electricity is producing right now (in g/kWh, with a leaf coloured from green to red) and the time it will be lowest over the next day, so you can pick a greener time to run the washing machine or charge the car. Figures come from the National Energy System Operator's free Carbon Intensity service; Northern Ireland and addresses outside Great Britain aren't covered (#401).

### Changed

- **More room at the top of the screen on phones.** The header and the page menu sit a little lower, clear of the edge that iOS dims.
- **The EV charger reading on the house view sits a little lower**, leaving room for the carbon intensity line above it.

## [1.1.0] - 2026-11-01

### Added

- **An illustrated house view for the Status page.** Choose House under Settings → Panel Controls → Energy Flow Display to see your solar, home, grid and battery readings around a drawing of a house, with the panels glowing while they generate, the battery filling as it charges, and moving lines that run through the inverter the way an inverter's own screen shows them. The orbit stays the default. With the house chosen, the page bar along the bottom becomes a menu button in the top-left corner (#422).
- **Current weather on the house view.** When weather is turned on in Settings, the house view shows the temperature, an icon for the current conditions, and how strong the sunlight is (in W/m², with a five-bar gauge). Hover over or tap the Solar, Grid or Battery reading to see its volts and amps (or the grid frequency).
- **Schedule and battery cards on the house view.** Under the house, one card shows whichever comes next, a charge or a Timed Export (for example Next Charge 23:30–05:30 or Next Export 16:00–19:00), and says Charging Now or Exporting Now with the battery icon pulsing while it runs. The other shows how many kWh are in the battery with a level bar.
- **Hide the Today statistics.** A new Show Today Statistics switch under Settings → Panel Controls removes the Today tiles from the Status page. The house view starts with them hidden, so it fits a phone screen without scrolling straight away (#422).

### Fixed

- **Switching a charge slot off no longer reports that it failed.** The slot was switched off, but the Control page waited for the old times to read back and showed "Charge slot did not confirm the change" after 15 seconds.

### Changed

- **A shorter header on phones.** The title reads HEM on narrow screens, leaving more room for the page.
- **The battery card has moved off the Status page.** The diagram already shows the battery's power, charge and mode; voltage, current, temperature, reserve and today's totals are on the Battery page.
- **The app opens faster.** Each page now loads the first time you open it instead of all at once, which helps most on a Raspberry Pi or a slow phone.

## [1.0.1] - 2026-10-31

### Fixed

- **ntfy and Pushover alerts no longer show raw `<b>` tags.** ntfy now gets clean plain text, and Pushover shows the important figures in bold the way Telegram does. Characters such as `&` in an inverter's host name also come through as written instead of as `&amp;`.

## [1.0.0] - 2026-10-31

### Changed

- **Long explanations fold away behind an ⓘ.** Controls on the Settings, Control, Planner, Octopus, Battery and Inverter pages now carry a one-line hint, with the full explanation one hover, tab or tap away on the ⓘ beside them, so the controls sit closer together. Warnings before something you can't undo stay on the page, just shorter.
- **Titles and labels are capitalised consistently.** Chart titles, legends, field labels and buttons across the app now use the same Title Case, including the Battery Health charts.

## [0.99.0] - 2026-10-31

### Changed

- **The Settings page is easier to find your way around.** Settings are grouped into Connection, Energy & Cost, Alerts, Display and App, with a menu down the side that jumps to each section and shows where you are. On a phone the groups sit in a row of tabs under the header, with no sideways scrolling (#402).
- **Rarely changed settings are tucked under Advanced.** The refresh interval, HTTP port, authenticated API listen address and browser origins, and chart grid line weight now sit behind an Advanced button in their sections, so the everyday settings are easier to spot.

### Fixed

- **A new API key message no longer vanishes early.** The "copy it now" notice for a freshly generated key could be cleared by the timer of an earlier message; it now stays until the next message replaces it.
- **Switches no longer show a setting that didn't save.** If saving Auto-Discovery, Enable Alerts or Enable Weather fails, the switch moves back.
- **The default ntfy topic follows a newly saved serial.** After you change the inverter serial and Connect, the generated `hem-<serial>` topic uses the new serial straight away rather than the one the page opened with.

## [0.98.0] - 2026-10-31

### Added

- **Battery voltage and current on the Status page.** The battery in the energy flow diagram now shows its voltage and current under the power reading, the same way solar and grid do. Thanks to @mikemonkers for the contribution (#421).

### Fixed

- **The battery gauge fill sits neatly inside its outline.** At high charge the fill no longer runs into the gauge's border, on desktop and mobile.

## [0.97.0] - 2026-10-31

### Added

- **HEM can calibrate your battery for you.** When the charge reading drifts, start a guided calibration from the Control page: HEM empties the battery to 4%, charges it to 100%, holds it there while the cells balance (2 hours by default), then puts all your battery settings back. It carries on after a restart and you can cancel at any time. Available on single-phase hybrid and AC-coupled inverters with low-voltage batteries (#418).
- **The Planner no longer mistakes car charging for house load.** With a GivEnergy EV charger, HEM takes the car's energy out of the home load it learns from, so evenings you charged the car stop raising the predicted load for every night. Without one, the new optional "Leave out load above" setting on the Planner page treats heavy hours as car charging. The House Consumption tile shows how much was left out (#400).

### Fixed

- **Solar totals no longer count overnight inverter output.** On several hybrid models the History solar line climbed through the night, dropped to zero at sunrise and then rose again, and the day's Generated total included the night-time climb. Solar now comes only from the panel counters on every single-phase model. Days already recorded keep their old values (#419).
- **The second panel string's daily total no longer disappears at dusk.** On some two-string systems PV2's energy for the day could drop out of the solar total in the evening.
- **Battery health charts label every day.** The X-axis no longer skips labels or cuts off the last one.

## [0.96.0] - 2026-10-30

### Added

- **HEM now tells you when a battery cell starts to drift.** Once a day it compares how far apart each module's cells are near full charge with a month or two ago, and sends a notification if the gap keeps growing or is already large. The Battery Health section on the Battery page shows each module's trend, or how many more near-full days it needs before it can judge (#393).
- **A warning when your battery's charge reading goes wrong.** Some GivEnergy BMS firmware (3007–3022 in reports) can make the state of charge jump many points at once, or freeze while the battery keeps charging or discharging. HEM now spots both, sends a notification and lists the days it happened under Battery Health, so you know when the battery needs a full discharge and charge to correct itself (#393).
- **Both battery warnings are on by default** and have their own switches under Settings → Notifications. They only send when you have Telegram, ntfy or Pushover set up.

### Changed

- **The SOC warning says how to recalibrate by hand.** Until HEM can run a calibration for you (#418), the warning and the Battery page explain how: set the reserve to 4%, Force Discharge until it stops, Force Charge to 100%, then put your reserve back.
- **INSTALL.md now explains how to restore a history backup** made by the scheduled backups (#378).

### Fixed

- **The Solar page's power chart shows its unit.** The axis now reads in W or kW instead of bare numbers.

## [0.95.0] - 2026-10-23

### Added

- **Battery Health on the Battery page.** HEM now keeps a daily summary for each battery module: how far apart its cells are, charge cycles, the hottest cell temperature and the capacity the battery reports. The Battery page charts them over months, so a failing cell or a fading battery shows up as a trend you can spot yourself. Each module's live cell spread is shown in its details, and State of Health appears for batteries that report their own capacity (#393).

### Changed

- **The battery SOC graph now sits above the module list** on the Battery page.

### Fixed

- **Resume Discharge now works during an Intelligent Octopus Go smart charge.** It turns the hold off instead of the hold pausing the battery again a moment later, and your usual reserve comes back. The Control page now says when the hold is why the battery is paused.
- **The Intelligent Octopus Go hold no longer undoes settings you chose.** It only starts when the battery is in plain Eco, so a manual Pause, Timed Demand or Timed Export is left alone.
- **The battery no longer discharges for a moment when one protection hands over to another.** For example, when temperature protection ends just as a smart charge starts, the battery now stays paused.
- **Restarting HEM in the middle of a smart charge keeps the battery held** until HEM has checked Octopus again, instead of letting it discharge for a few minutes.
- **The Octopus page only says the battery is being held while it really is.**
- **One failed refresh no longer hides the Intelligent Octopus Go and Saving Sessions settings.** They stay on screen with the last values until the next refresh works.

## [0.94.0] - 2026-10-23

### Added

- **Your battery no longer empties into your car on Intelligent Octopus Go.** Octopus can charge your car outside 23:30–05:30, and the battery would then cover the car's charging instead of the cheap grid. Turn on "Hold The Battery While Octopus Smart-Charges Your Car" on the Octopus page and HEM reads your planned charges from Octopus, pauses the battery while a smart charge runs, and puts it back to Eco with your usual reserve when the charge ends. The page lists upcoming charges and shows when the battery is being held. Boost charges are billed at the peak rate, so the battery still helps with those, and if HEM can't get your charges from Octopus the battery behaves as normal. It works alongside the Load Discharge Limiter (#394).

### Changed

- **Every on/off setting is now the same slide switch.** A few settings were tick boxes and the Control page drew its own switches in two sizes. They now all match, and screen readers can name every one of them, including the Auto Winter, Load Discharge Limiter and charging slot switches that previously had no name.

### Fixed

- **Turning off automatic plan applying straight after changing the lead time now sticks.** Changing the minutes on the Planner and then clicking "Apply charging plan automatically" could ignore the click, leaving it on.

## [0.93.1] - 2026-10-23

### Fixed

- **Planner settings changed with the arrow buttons now save.** In Firefox, changing the Minimum Battery Level, the auto-apply lead time or the battery efficiencies on the Planner page with the little up/down arrows was never saved, so the old value came back as soon as you left the page. These settings now save a moment after you stop changing them, when you press Enter, and when you leave the page, in every browser (#391).

## [0.93.0] - 2026-10-22

### Added

- **Automatic backups of your history.** HEM now takes a checked copy of `history.db` every day and keeps the last 3, in a `backups` folder next to your settings unless you choose another folder, such as a NAS share. Copies are safe to take while HEM is running, which copying the file yourself is not. Settings has a new History Backup section showing the last backup, with a Back up now button, and you can change how often backups run and how many are kept. If a backup fails, for example because the share isn't mounted or the disk is nearly full, the previous one is left untouched and you get an alert. You can include `settings.json` too, but it holds your Octopus key and alert tokens, so only do that if the folder is private (#379).

### Changed

- **History no longer grows faster when you shorten the poll interval.** HEM now stores one reading a minute however often it polls, averaging power and temperature readings across the minute, so a 10-second poll uses the same space as the 60-second default. The live display still updates at your chosen rate, and readings you already have are kept as they are (#379).

## [0.92.2] - 2026-10-20

### Changed

- **The Saving Sessions controls on the Octopus page are easier to tell apart.** The mode buttons are now Off, Alert Only and Alert And Export, and they only decide what HEM does for sessions you have joined. Joining has its own section, with the tick renamed to "Join Sessions For Me". It now stays visible while Saving Sessions is Off, with a note that joining is paused, so you can untick it before turning alerts back on (#377).

### Fixed

- **Saving from an out-of-date Octopus page no longer undoes a change made elsewhere.** With the page open in two places, changing the join tick or the export settings on the older one could switch Saving Sessions back and stop an export that was running. HEM now saves only what you changed, and tells you when your export settings won't be used because Alert And Export isn't chosen.
- **Unticking "Join Sessions For Me" takes effect even while a check is running.** Before, a session could still be joined moments after you unticked it.

## [0.92.1] - 2026-10-19

### Fixed

- **Joining Saving Sessions automatically now works.** With "Join New Saving Sessions Automatically" ticked, Octopus turned down every join HEM asked for, so you got a "could not join" warning and had to join in the Octopus app. HEM now joins the session and confirms it on your account as intended. A session HEM already tried and failed to join is not retried, so join that one in the app (#366).

## [0.92.0] - 2026-10-19

### Added

- **Charge slots now show the charge limit and warn when it will hold the slot back.** Each enabled slot under Charge Schedule says what the inverter's charge limit is, and if that limit can't deliver the slot's Target SOC in the time available it says how far the battery would get. The warning follows the times and Target SOC as you edit them, and stands aside while Adaptive Charge or the Forecast plan is managing the limit (#362).
- **Optional automatic joining of Saving Sessions.** Tick "Join New Saving Sessions Automatically" on the Octopus page and HEM asks Octopus to join each Saving Session it offers your account, then checks your account shows it before telling you or booking an export. Each session is tried once only, an account that has not signed up to Octoplus Saving Sessions is left alone, and if a join fails you get a message and HEM does not try that session again. It is off unless you turn it on.

## [0.91.0] - 2026-10-17

### Added

- **Book a one-off export from the Control page.** Under Timed Export, "Export Once" lets you pick a slot, a date and the start and end times. HEM puts the export into that slot shortly before it starts and puts the slot back to how it was afterwards, so it never repeats the next day. You can cancel it, or stop one that is running. Cosy and Agile treat it like any other export window (#366).
- **Octopus Saving Session alerts.** Choose "Alert Only" at the top of the Octopus page and HEM tells you through Telegram, ntfy or Pushover when you have joined a Saving Session, and again about half an hour before it starts. Only real Saving Sessions count; Weekend Happy Hours and other events are ignored.
- **Optional automatic exports for Saving Sessions.** Choose "Activate Export" and HEM books an export for every session you have joined, using the slot you pick, and puts the slot back when it ends. You can skip any session, and you get a message when an export starts, finishes or cannot run.
- **Hide gas if you are electricity only.** A new "My Home Has Gas" setting, on by default, stops HEM fetching gas readings and removes gas from the Octopus page, from Settings and from the CSV and PDF exports.

### Changed

- **The Octopus tab now appears as soon as your account number and API key are saved.** The separate "Enable Octopus data" tick is gone: saving both turns on the tab, the meter-reading import and Saving Sessions, and clearing the account number turns them off. If you had saved your details but left the old tick off, the import will now start after you update.
- **Labels are now consistently Pascal Case.** Headings, buttons, table headers, chart legends and status badges across the app capitalise every word (for example "Retry Now", "Period Totals" and "Export All").

## [0.90.0] - 2026-10-14

### Added

- **Cosy and Agile now tell you when something is stopping them.** A battery pause, a manual Force action or a safety limit can stop a tariff schedule setting its times. The Control and Inverter pages now say so, with the reason, and the Cosy or Agile row reads "On hold" until it clears. The log says it too.
- **A warning and an alert when a Cosy slot can't start.** If Cosy is held back while one of its slots is running or about to start, and the battery hasn't reached the slot's target, a banner appears on every page and one notification goes to whichever of Telegram, ntfy or Pushover you have set up. You get one per slot, and it follows the main alerts switch (#366).

### Fixed

- **Cosy now sets its charge times even when an export or Timed Demand was set up elsewhere.** An export or discharge schedule created in the GivEnergy portal used to make Cosy skip the whole night without a word. Only a pause, a manual Force action or a safety limit holds it back now (#366).
- **A Timed Export schedule that gave up now recovers on its own.** After repeated failed attempts it used to stay stuck until you saved the schedule again, skipping every later export and keeping Cosy and Agile off the inverter. It now picks up again once the inverter settles, and retries about every half hour if it doesn't.
- **The status page names the automation that is really running.** With Timed Export in an error state it kept showing Timed Export even while Cosy, Agile or Auto Winter was charging.

## [0.89.3] - 2026-10-12

### Fixed

- **A stalled browser connection can no longer freeze the app's live data.** Opening the page from a phone on flaky Wi-Fi or a dropped Tailscale route could hold up polling and the status pages for everyone until the connection timed out. New connections that don't take their first update within ten seconds are now dropped (#365).

## [0.89.2] - 2026-10-12

### Fixed

- **The charge rate on the Control page no longer flickers to "as last read".** It only allowed a minute, the same as the default poll interval, so a healthy reading was marked out of date just before each new one arrived. It now allows 90 seconds, and the age reads in seconds until two minutes.

## [0.89.1] - 2026-10-11

### Fixed

- **The Planner no longer crashes when you open the Solar chart with a past range shown.** Choosing a range under "Show past" and switching to Solar showed "Something went wrong — Invariant failed" instead of the chart. Both charts now draw for every range (#364).

## [0.89.0] - 2026-10-11

### Added

- **The Planner's past view now reaches back 30 and 90 days.** Choose 30 days or 90 days under "Show past" to compare earlier nights' plans with what the battery and the sun actually did over a longer stretch.
- **The charge rate shows what the inverter last reported.** Beside the charge setting, the page now shows the rate the inverter is holding, so an unsaved slider can't pass for the inverter's own value. Once a reading is more than a minute old, it says how long ago it was read.

### Security

- **Patched katex**, a development-tooling dependency that GitHub flagged for a prototype pollution advisory. It isn't part of the shipped app, so nothing changes for users.

## [0.88.0] - 2026-10-11

### Added

- **The Planner can now show the past.** Pick 24 hours, 3 days or 7 days under "Show past" on the Battery and Solar charts and the earlier decisions appear behind the forward view: the battery level and solar the planner expected at the time, in their own colours, against what the battery and the sun really did. Short notes say how far out the plan and the forecast were, and a list underneath gives each night's decision with the reason the planner gave, so you can see why it did what it did (#361).

### Changed

- **The planner no longer warns that holding at a target is unconfirmed.** The note under the strategy picker asking you to check the battery on the first night is gone from every model. If a hold doesn't behave on your inverter, please report it.

### Security

- **Updated bundled libraries** to pick up fixes for the security advisories GitHub flagged, along with the usual Tauri and tooling updates.

## [0.87.0] - 2026-10-11

### Added

- **A "Cheapest overall" charging strategy for the planner.** Choose it under Plan settings and the planner picks whichever charge target costs least until the next cheap period, then holds it through the cheap window. It charges further when the sun might not show up, so the house doesn't end up on peak-rate power, and leaves room for the day's solar when exports earn little. To judge that it needs your import rates, and your export rates if you have them, set in Settings. It never goes below what your Minimum battery level needs, and a minimum of 0% still means no grid charging. "Keep a minimum" stays the default (#359).
- **Octopus Go style cheap windows that start on the half hour are priced at their own rate** when the planner compares how much to charge.

## [0.86.1] - 2026-10-11

### Added

- **The planner now keeps a history of its decisions.** Each night's plan, with the solar forecast it was based on, is stored for 90 days, so a past night can be compared with what the battery and the sun actually did. A page to browse it is coming next; recording starts now, so there is history to look at when it arrives (#361).

## [0.86.0] - 2026-10-09

### Added

- **The planner can charge to a target and then hold it through the cheap window.** Pick "Hold through the cheap window" under Plan settings and the planner charges only as far as the lowest level that lasts until the next cheap period, then holds the battery there while the grid supplies the house until the cheap rate ends. Until now it charged at full rate for as short a time as possible and let the battery run the house for the rest of the cheap window, losing energy charging the battery only to empty it again. Keeping a minimum is still the default (#359).
- **Holding at a target is confirmed on Gen 3 hybrids.** On other inverters the planner shows a note asking you to check, on the first night, that the battery stays flat once it reaches the target.

## [0.85.7] - 2026-10-09

### Fixed

- **The planner charges overnight again when the battery would otherwise run flat.** With the Minimum battery level at or below your inverter's battery reserve, the planner said no charge was needed even when the battery would sit empty on grid power until the sun came up. It now charges in the cheap window whenever the battery would otherwise run empty before the next one, and the export advice no longer sells energy you'll need to buy back later that night (#360).
- **A Minimum battery level of 0% means the planner never charges from the grid.** The setting explains this beside the input, along with what a minimum at or below your battery reserve does.
- **The planner no longer suggests a pointless one-minute charge.** A dip before the cheap window, which charging in that window can't help, is no longer treated as a reason to charge.

### Improved

- **The Forecast tab is now called Planner.** It's the name everyone uses for it. Bookmarks and your panel visibility settings carry over unchanged.

## [0.85.6] - 2026-10-06

### Improved

- **The Refresh Interval setting now explains its effect on your GivEnergy cloud history.** Your WiFi dongle passes each reading the app asks for on to the cloud, which stores it as a data point, so a short interval makes the cloud history much larger (#347).

## [0.85.5] - 2026-10-04

### Fixed

- **The daily consumption report now actually sends.** Since June the scheduled Telegram report never fired. It now goes out at the time you choose, and if you turn it on (or restart the app) shortly before that time you still get this morning's report rather than waiting a day.
- **Every switch on the Settings page now works with a keyboard and a screen reader.** Only four of nineteen switches were announced by name; all of them are now labelled, can be tabbed to, and flip with Space or Enter.
- **Saving settings can no longer overwrite what you configured with defaults.** On a slow or failing connection the Save buttons for Notifications, Auto Winter, the Load and Temperature limiters, the Discharge Schedule Minimum SOC, Adaptive Charge and the Agile thresholds could be pressed before your saved settings had loaded. They now stay off until the settings have loaded, and if they can't be loaded they stay off and say why. The Notifications form is also locked until it has loaded, so nothing you type is lost.
- **A failed attempt to switch Alerts or Auto-Discovery on or off now shows a clear message** instead of failing silently.

### Improved

- **The log now records how your inverter model was identified.** At startup it notes the device code and firmware, whether the code was recognised exactly, and warns once if it isn't recognised, which makes support requests easier to diagnose.

## [0.85.4] - 2026-10-04

### Fixed

- **The Battery Charge and Discharge Power Limits now really limit the power on single-phase hybrid inverters.** The slider is a share of the inverter's maximum, but these inverters read the setting as a share of the battery's size, so on a large battery a limit like 62% still charged at full power. HEM now works out the right setting from your battery size, and the forecast and Adaptive Charge use the same conversion (#346). If you set a limit with an earlier version, set it again.
- **Saving a power limit now waits for the inverter to confirm it.** The "Applying changes to inverter" notice used to vanish after a few milliseconds, before the inverter had taken the new value. It now stays until the inverter reports the change, and says so if it hasn't been applied within about 20 seconds, for example because a Force Charge is holding limit changes.
- **The power limit sliders move in 1% steps and show what the inverter will actually hold.** Neighbouring percentages can map to the same inverter setting, so the figure beside the slider is the value a save will really apply.

## [0.85.3] - 2026-10-03

### Fixed

- **Force Charge works on 10-slot inverters even when the battery is already above your first charge slot's target.** Gen 3, Gen 4, All-in-One and HV inverters stop charging at the lower of the overall target and the first slot's own target, so Force Charge could do nothing. It now raises the first slot's target for the duration and puts your value back when you stop.
- **Battery lifetime charge and discharge totals are filled in for Gen 1, Gen 2, Gen 3 and AC-coupled inverters.** They come from the first battery, falling back to the inverter's own value, and a battery that briefly stops answering keeps the last total instead of dropping to zero.

### Added

- **A warning in the Logs when the inverter's clock is five or more minutes out.** The inverter resets its Today counters at midnight by its own clock, so a clock left on GMT through summer resets them an hour late. Use Sync Time to correct it.

## [0.85.2] - 2026-10-03

### Fixed

- **Average lines are gone from the cumulative History graphs.** They still appear on the power, SOC, temperature and grid voltage charts, but the daily energy counters and the Import Cost / Export Income totals no longer draw one — a running total has no meaningful average, and the number changed with the range you picked (#345).

## [0.85.1] - 2026-10-03

### Fixed

- **The charge and discharge power limits behave consistently across every inverter.** The Inverter page now shows the same percentage as the Control page instead of half of it on hybrid inverters, the sliders on those models move in steps they can actually save, and they follow changes made elsewhere instead of sticking on an old value (#346).
- **Gateways save and read back their charge and discharge limits correctly.** HEM now uses the same limit settings for the Gateway as GivTCP does, so a value above 50% is accepted and shown at the right level.
- **The Inverter Active Power Limit is only offered where it works.** On three-phase and HV models the slider wrote a setting those inverters never read back, so it is now hidden there and the API refuses the request rather than reporting a success that changed nothing.

## [0.85.0] - 2026-10-02

### Added

- **History charts can show the average of each plotted series.** Enable History Chart Averages in Settings to add a fixed dotted line per series over the selected period, and to surface the same window average in the chart tooltip (#345).

## [0.84.1] - 2026-09-26

### Fixed

- **Solar generation starts at the right value on Gen3 hybrid inverters.** A separate inverter reading could make the History chart count energy before the panels had generated it, then drop back when the panel counters started moving. HEM now uses those panel counters from the beginning of the day, so the chart and period total no longer overcount the false rise (#338).

## [0.84.0] - 2026-09-21

### Fixed

- **Commercial AIO systems are no longer advertised as supported.** HEM now leaves Commercial AIO/EMS devices unclassified instead of routing them through residential or three-phase support, while residential AIO and ordinary EMS support remain unchanged.

## [0.83.7] - 2026-09-19

### Added

- **Authenticated battery pause now works on legacy AC3 inverters.** HEM pauses the battery directly on this hardware, owns the finite pause timer itself, and no longer refuses the action because the newer schedule registers are unusable there.

## [0.83.6] - 2026-09-18

### Added

- **Headless installs can now update themselves in one command.** The Debian package ships `givenergy-local-update`, which downloads the latest release, checks it against the published digest, restarts the service, and puts the previous version back if the new one will not start. Turn the weekly timer on with `sudo systemctl enable --now givenergy-local-update.timer` and it keeps itself current, or leave it off and run the command when the dashboard reports a new release (#315).

## [0.83.5] - 2026-09-17

### Fixed

- **Battery controls recover after upgrading from older versions.** HEM can now safely stop legacy Force Charge and Force Discharge actions after identity tracking was introduced, without treating an unverified record as confirmed automatically.

## [0.83.4] - 2026-09-16

### Fixed

- **Adaptive Charge no longer stalls when the charge limit is set to zero.** A zero Battery Charge Power Limit is a valid setting, but Adaptive Charge treated every zero reading as invalid and stopped adjusting the limit until something else changed it. Zero limits are now handled like any other value, including restoring them when a period ends or the mode is turned off (#316).

## [0.83.3] - 2026-09-16

### Fixed

- **Battery controls recover safely after interrupted commands.** Force Charge, Force Discharge, and native pause actions now retain recovery state until the inverter confirms the exact restored settings, while reconnects and inverter identity changes fail closed instead of risking a write to the wrong device.
- **Authenticated integrations can use native battery pause controls safely.** HEM exposes capability-aware pause actions and status reporting, while unsupported inverter families reject unsafe remote mutations instead of guessing at registers.
- **Headless installs explain how to generate the first API key.** Remote browser users now have documented SSH and temporary console-forwarding workarounds for the deliberately local-only security settings.

## [0.83.2] - 2026-09-14

### Fixed

- **CT meter readings no longer lose solar after the counter rolls over.** The Meters page explains that the import and export counters wrap and points to the Inverter page for accurate lifetime totals, while solar generation continues correctly after a rollover.

## [0.83.1] - 2026-09-13

### Fixed

- **Octopus tariff costs sync again when historical rates have no start date.** HEM now accepts the open-ended tariff records returned by Octopus instead of stopping with an “invalid type: null” error.

## [0.83.0] - 2026-09-13

### Added

- **ARM servers can now run the Docker image.** The published container now includes a native linux/arm64 build alongside amd64, so Raspberry Pi, ARM NAS boxes and ARM cloud hosts can `docker pull` it directly instead of hitting a "no matching manifest" error.

## [0.82.0] - 2026-09-11

### Added

- **API keys are generated for you and shown once.** The Remote / Mobile Network Access screen now creates a long random key instead of asking you to invent one, and HEM stores only a verifier, so the key cannot be read back from settings or backups. Existing keys keep working until you generate a replacement.
- **Remote access settings take effect immediately.** Changing the port, listen address or allowed browser origins rebinds the running authenticated API without a restart, and fresh installs listen on this machine only until you explicitly widen them — installs configured before listen addresses existed keep their current behaviour, with a warning on the settings screen.
- **The authenticated API resists abuse.** Failed sign-in attempts are rate limited, oversized requests are rejected, battery-control starts are budgeted per key, and security events and battery commands are recorded to a local audit trail without ever logging your key.
- **Battery commands from integrations are reliable and honest.** Every start or stop returns a `command_id` you can poll until the inverter confirms it, a timed-out retry with the same idempotency key can no longer queue a second charge, and if the connection drops mid-command HEM stops the action when it recovers instead of leaving the battery forced.

### Changed

- **The external snapshot returns less.** `GET /api/snapshot` on the authenticated API now returns a deliberately limited operating view — power flows, battery state, temperatures and today's counters — instead of the full internal snapshot.
- **Security-sensitive settings can only be changed on the machine running HEM.** The API key, port, listen address, browser origins and battery-control toggle are no longer writable through the unauthenticated network settings endpoint, so a visitor to your dashboard cannot grant themselves a key or switch on remote control.
- **Integrations that start battery actions must send an idempotency key.** Every control POST now needs an `Idempotency-Key` header; see the [remote-control guide](REMOTE_CONTROL.md) for the exact format and retry semantics.

### Fixed

- **The Forecast page's Tomorrow numbers stay right after midnight.** Planning a charge window shortly after midnight no longer leaves that window's energy out of Tomorrow's import and export tiles, and the totals are also correct in time zones offset by half an hour and across daylight-saving changes.

## [0.81.0] - 2026-09-08

### Added

- **Control battery Quick Actions from your own software.** The authenticated API can now start and stop Force Charge and Force Discharge, using the same behaviour as the app's buttons. Battery control is off by default and requires a separate permission toggle alongside your API key.
- **See what the battery is doing and why.** A new status endpoint reports its operating mode, measured activity, schedules, automation and restrictions, with a countdown for known Quick Action windows and clear flags when readings are unavailable or stale.
- **Set up remote integrations without Developer Mode.** API key, port and battery-control permission now live under Remote / Mobile Network Access. The new [remote-control guide](REMOTE_CONTROL.md) includes curl commands, JavaScript and Python examples, and advice on checking results and restoring normal operation.

## [0.80.1] - 2026-09-06

### Fixed

- **Settings can be saved on Windows again.** Version 0.80.0 could show an “Access is denied” error when saving Timed Export or any other settings on Windows. Saves now complete normally, and the platform-specific path is covered by the Windows test suite. (fixes #300)
- **Platform-specific behaviour is checked on its native operating system.** The full backend and frontend test suites now run on Windows and macOS as well as Linux, including the macOS launcher and Windows test-process cleanup, so operating-system regressions are caught before release.
- **New Proxmox installs use the current release installer.** The LXC bootstrap had remained pinned to an older release; it now starts from the matching release tag again.

## [0.80.0] - 2026-09-05

### Added

- **Applying a Forecast plan can no longer leave you half-scheduled.** If the second step of applying the recommended charge window fails, the part that already went through is rolled back — your previous slot restored, or the slot cleared if there wasn't one — instead of leaving an armed charging window you didn't ask for.
- **The charge-mode dropdown responds instantly.** Switching between Eco and the timed modes now updates straight away and reconciles with the inverter in the background, instead of waiting for the next poll to catch up — and a request that fails puts the old mode back.

### Fixed

- **On Raspberry Pi the app now starts with a clean picture.** Recent Raspberry Pi OS versions could show the window mangled by horizontal lines on launch, and only maximising it fixed the display. The app now notices it is running on a Pi and starts its display in the compatibility mode that avoids the corruption — no launcher tricks or settings needed. If you want to try the normal accelerated display again anyway, `GIVENERGY_LOCAL_ALLOW_GPU_RENDERER=1` switches it back on. (fixes #298)
- **History repair will never run without a safety copy.** If the database cannot be backed up — for example because the disk is full or read-only — startup stops rather than rewriting history without a recoverable original.
- **Weather settings no longer occasionally revert.** Saving your location or forecast options at just the wrong moment could silently undo the change; the weather refresh now merges its update instead of overwriting what you saved.
- **A glitched day no longer overcounts history.** When the inverter's daily counter falsely resets twice in a day, the energy and cost figures no longer count the phantom segment twice — while a genuine reset from a same-day reboot is still counted properly.
- **EV charger session stats hold steady through flaky reads.** A momentary failed read no longer blanks the charger's voltages or resets the session figures, sessions longer than 18 hours no longer gain phantom hours, and a charger that answers the network but then fails its reads shows as Disconnected rather than Not Found.
- **An unplugged CT clamp now drops off the dashboard instead of freezing.** A meter that stops responding used to leave its last power reading on screen indefinitely; it now disappears after a few failed reads, while a brief hiccup still rides through untouched.
- **A completely flat battery stays visible.** A battery resting at 0% was treated as missing and vanished from the battery panel; it now shows as empty.
- **A Cosy schedule with an invalid time no longer fakes a session.** A slot with a malformed start or end time is skipped instead of the app reporting an active Cosy session that never charges anything.
- **The Logs page survives a backend restart.** Restarting the app no longer makes the logs view show duplicate lines under clashing row keys.

## [0.79.0] - 2026-09-02

### Added

- **The Battery projection now shows what happens if you change nothing.** A third line plots the next three days with the schedule already in your inverter — charge slots filling to their target overnight, discharge slots draining to their floor — so you can put it beside the "if solar only" and "if charge enacted" lines and see exactly what tonight looks like if you leave everything as it is. Each line can be switched on and off from a legend under the chart. (fixes #297)

## [0.78.3] - 2026-09-02

### Fixed

- **Overnight "sunshine" is finally gone.** When the sun is properly down — worked out from the location you've saved for the weather feature — the few watts of noise a dark string picks up while the EV charger runs now read as zero, and the stale daily-solar total some firmware still reports before dawn no longer shows as today's solar. On AC-coupled systems "solar today" now comes from the per-string registers or a solar CT clamp instead of the inverter output register, which isn't solar at all. (fixes #261)

- **Mid-sized solar spikes from a CT clamp are caught too.** The guard from 0.78.1 stopped day-sized counter jumps, but a stuck counter could slip a smaller jump under the limit and quietly inflate the day's solar until midnight. Every new read is now checked against the previous one, so nothing the clamp couldn't physically produce gets through — and a counter that has genuinely jumped still keeps the solar generated so far. (fixes #294)

- **The update banner keeps itself current.** An instance left running for days used to freeze its "new version available" banner at whatever was newest when the page loaded, pointing "View release" somewhere stale. The banner now re-checks every hour on its own — no reload needed. (fixes #296)

## [0.78.2] - 2026-09-01

### Fixed

- **A single bad meter read no longer knocks the day's solar figure down to zero.** Yesterday's corruption guard stopped a corrupt CT-meter read from inflating the day's solar, but recovering from it dropped the figure to nothing until midnight. Recovery is now staged: a one-off corrupt read is ignored and the true figure returns on its own a minute later, while a counter that has genuinely jumped keeps the solar already generated that day and carries on from the new reading — and a corrupt clamp still never takes healthy ones down with it.

- **The Forecast page's chart tabs now work properly with keyboard and screen readers.** The tabs could be clicked but not reached or switched with arrow keys, and screen readers couldn't locate the chart each tab controls. Also fixed a small glitch where emptying the "minutes before the cheap window" field made the plan summary name the wrong trigger time.

## [0.78.1] - 2026-09-01

### Fixed

- **A corrupt meter read can no longer hijack the day's solar total.** On setups where the panels are measured by a CT clamp, a single bad read of the meter's energy counter could blow the day's solar figure up to nonsense (one reporter saw 1,128 kWh) and pin it there until midnight. Implausible jumps are now discarded and the counter re-seeds itself — the same corruption defence the rest of the energy figures already had. (fixes #294)

## [0.78.0] - 2026-09-01

### Added

- **The charge plan can now apply itself — and tell you when it does.** Switch on "Apply charging plan automatically" on the Forecast page and the app rewrites charge slot 1 from the latest plan a few minutes before each cheap window (you choose how many), then sends a notification saying what happened: the charge it applied, when no charge was needed, or why it stood down. While it's on, the older nightly auto-refresh stands down with it, so charge slot 1 gets exactly one automatic write a day — and nights when Adaptive Charge is driving the charge rate are left to it.

- **All the plan's settings now live on the Forecast page.** Battery charge/discharge efficiencies, the minimum battery level and the automatic-plan toggle sit in a "Plan settings" section on the plan card, replacing the controls that used to be in Settings. The old auto-refresh toggle is folded into the new one — turning automatic planning on, or editing the lead time, upgrades you to auto-apply — and if you had auto-refresh on, it simply keeps working until you touch the new control.

- **The Forecast page now leads with today's recommendation.** The plan card is the first thing on the page, with the charge, window, lowest battery and cost laid out as tiles, and the battery, solar and home-use charts hide behind tabs instead of stacking the whole page.

## [0.77.0] - 2026-09-01

### Added

- **The charge plan can now look after itself.** A new "Auto-refresh charge plan" setting re-sizes charge slot 1 from your live battery shortly before each cheap period, and clears it when no charge is needed — so the inverter stops repeating yesterday's charge night after night. While it's on, the planner owns charge slot 1 (the Control page says so right on the slot), and nights when Adaptive Charge is driving the charge rate are left alone.

### Fixed

- **Charge plans now hold the minimum they promise.** The plan used to work out one slot duration and repeat it every night; if the forecast trough fell after the charge window, the battery could still sink below your minimum even though the plan claimed otherwise. Plans are now worked out one charge at a time from the live battery — the shortest full-power charge that keeps you above the floor until the next cheap period (issue #283).

- **The Forecast chart's "SOC if charge enacted" line no longer rises before the charge window actually starts.** Short windows were drawn across the whole hour they sat in, so a 23:30–23:59 plan showed the battery climbing from about 22:00. The line now hugs the projection until the window opens and rises exactly between the start and end markers.

- **Tomorrow's expected import under a charge plan is right again for plans made late at night.** A plan made between 23:00 and midnight counted the charge against the wrong day, so the Tomorrow import figure could miss the charge window's electricity entirely.

- **The app no longer pauses live updates while it rewrites the nightly charge plan.** On some inverter models the re-plan could hold up the live read-out for around ten seconds; it now uses the same background queue as every other control action, so graphs and gauges keep updating.

### Internal

- Full code review of the auto-refresh feature (CODE_REVIEW.md): every blocking and minor finding addressed — the Adaptive Charge interaction is pinned by tests, charge-limit coverage added for AC-coupled and three-phase models, and the plan payload dropped a field that was always 100 by design.

## [0.76.0] - 2026-08-31

### Added

- **Timed Export is now a schedule that runs itself — set it once and forget it.** Pick your export windows (say 16:00–19:00), press Arm, and the app takes over from there: between windows the inverter sits in its normal Eco mode covering the house, at the start of each window it switches itself to full-power export, and when the window ends it switches back to Eco. The single Timed Export button now tells you where you are at a glance — waiting for the window, exporting now, held by a discharge pause, or a problem that needs your attention — and the Control page shows when the next export starts and when Eco resumes. Everything runs on the inverter's own clock, so a headless box kept in UTC won't shift your windows (issue #289).

- **The app now waits for the inverter to confirm before claiming a change worked.** Battery mode changes and schedule edits show an "Applying…" banner (which survives switching to another tab) until the inverter has actually accepted the change, and a request the inverter refuses now comes back with a clear error and what to do next instead of a success message that wasn't true. If a save fails part-way through, the previous schedule is put back, so the inverter is never left with half a schedule on it.

- **A failed or interrupted stop now finishes itself.** If Timed Export couldn't be switched off because the inverter was busy — or the app or the connection dropped mid-stop — it picks the stop back up on its own and settles on Eco, instead of leaving the battery exporting with the schedule showing Off.

### Fixed

- **Stop now really stops on inverters that switch themselves back on.** Some firmware quietly re-arms discharge whenever an export window is programmed into it, which made Timed Export impossible to turn off: you'd press Stop and it would start exporting again on its own. The app now recognises this behaviour and works around it, so Stop leaves you in Eco and keeps you there.

- **A corrupted battery-voltage reading no longer fires a breaker-trip alert.** One particular corrupt reading (-0.0 V) looked just like a genuine 0 V complete-disconnect measurement and could send a false alarm; it's now recognised as garbage.

- **History charts show 24-hour times everywhere.** The time axis used to follow the browser's locale, so an en-US machine got "04:40 PM" mixed into an otherwise 24-hour app; it's HH:MM across the board now.

### Internal

- Full verification review of everything since v0.75.9 (CODE_REVIEW.md pass 2): the reconciler's ownership rules, the durable stop marker, and the transactional write paths checked line by line; no blocking findings.
- The Playwright suite now resets backend-owned schedule state between tests, not just the simulated inverter, so specs can't leak an armed schedule into each other; a new harness-only reset endpoint answers 404 in normal runs.
- Modbus retry waits are jittered so a queue of retries no longer hammer the adapter in lockstep; history day-boundary maths takes an explicit timezone (production behaviour unchanged); the forecast night-window test is pinned to a fixed date; the "connection lost" error predicate no longer conflates "never connected" with "the connection dropped".

## [0.75.9] - 2026-08-29

### Fixed

- **The Forecast tab is now on the website — with a screenshot.** The feature shipped in v0.75.0 without a launch entry: the release notes jumped straight to its follow-up fixes, and neither the website's feature grid nor the README mentioned it. The site gains a "Forecast & Charge Planning" card with the new forecast screenshot in the gallery, the README gains a Forecasting & Planning section, and the FAQ explains the calibration period and why charge recommendations need import tariff windows configured.

- **The website's feature list now covers everything that ships.** The Octopus smart-meter dashboard (supplier import, export and gas usage with billing costs and CSV/PDF export) had no card — only the Cosy and Agile automations did — and the compatibility list was missing the Gateway. Both are listed now, and the README's alert section finally names Pushover alongside Telegram and ntfy.

### Internal

- Changelog backfill: the Forecast tab — a 48-hour solar forecast calibrated against your own generation history, a learned household consumption profile, an hour-by-hour battery projection, and an overnight charge plan you can apply with one tap — shipped as the headline feature of v0.75.0, but the launch entry was never written. Only its follow-up fixes appear in the later release notes; this entry stands in for it.
- Release publishing now marks the release latest in a standalone PATCH and re-asserts it on retry. GitHub silently drops `make_latest` when it rides along in the same PATCH that flips `draft=false` (v0.75.7 and v0.75.8 both published unmarked that way), so the marker only lands on a separate request against the already-public release.
- DESIGN.md caught up with the current architecture (module tree including the sanitizer, state machines, forecast, alerts, EVC, Octopus, history and weather modules; the post-rename `EnergyOrbitDiagram`; the full API endpoint table; the store's current shape). AGENTS.md pins Vite 8 (it claimed 9), lists `OctopusPage` and `octopus.rs`, and includes Pushover in the alert delivery paths.

## [0.75.8] - 2026-08-28

### Fixed

- **Saving a Timed Export window now switches Timed Export on — the same as saving a Timed Discharge window always has.** The two editors used to behave differently: a saved Timed Discharge window took effect immediately, but a saved export window only stored the times and left you to press the Timed Export button yourself, so a window set in advance quietly never fired. Saving an enabled slot of either type now activates its mode, and the old "Discharge Schedule" section is renamed Timed Export so it matches the button it drives (issue #289).

## [0.75.7] - 2026-08-28

### Fixed

- **Updating on Linux/Proxmox no longer fails with a 404 when a release has just gone out.** The in-container updater now retries the package download a few times instead of giving up on the first failure, which covers the brief window where GitHub already lists a new version but its download link isn't serving yet (issue #291).

### Changed

- **The Proxmox update command now refreshes itself when the app package is updated.** The in-container `update` command used to stay frozen at whatever installer version created the container, so updater improvements never reached existing setups; every package update now carries a fresh copy and installs it automatically, with the retry hardening above included.

- **Releases no longer go public until every platform's installer has been uploaded.** Previously whichever platform finished building first made the release visible on GitHub, so for a few minutes the latest version could be missing some downloads; releases are now published in one step once all installers are present (issue #291).

## [0.75.6] - 2026-08-28

### Fixed

- **Overnight "sunshine" on a quiet PV string during EV charging now reads as zero.** The inverter can report a trickle of phantom generation on a dark string under electrical noise — typically while an EV charger is running nearby — and because the reading also carried a small phantom current, the earlier overnight-suppression fix let it straight through to the charts, night after night in the reporter's capture. A string that is genuinely producing always sits at its full working voltage, so a handful of watts on a near-dark string is now treated as noise whatever the current reading claims (issue #261).

## [0.75.5] - 2026-08-27

### Fixed

+- **The overnight-charge planner no longer over-buys when its first estimate maxes out what the window can deliver.** On a narrow cheap window with a deep forecast deficit, the planner's opening estimate could already exceed what the window can physically charge — and when that maximum turned out to be more than the battery actually needed, the planner kept recommending the full amount instead of trimming it back. The recommendation is now always trimmed to the smallest nightly charge that still keeps the battery above your minimum, so the dashed with-charge line hugs your minimum instead of floating above it.
+
+- **Forecast charts now space their points by real time.** The solar, consumption and battery charts previously laid points out evenly like beads on a string, so the "now" marker sat a whole slot wider than its true position and any missing forecast hour squeezed the following points together. Every point now sits at its actual time, which keeps the three charts aligned hour-for-hour.

## [0.75.4] - 2026-08-27

### Fixed

- **Eco mode now stays on when your schedule uses the later slots.** On Gen3 inverters the app has to clear the discharge schedule when you switch to Eco — the inverter firmware otherwise re-arms timed discharge all by itself the moment any slot is set — but that clear only covered the first two slots, so a schedule using slots 3–10 kept dragging the inverter straight back out of Eco and it looked like Eco simply wouldn't stay on. Switching to Eco now clears every slot your inverter supports, and your schedule is still backed up and restored automatically the next time you switch back to Timed (issue #289).

- **Switching battery modes no longer reports a failure while the change is still being applied.** An Eco switch on a ten-slot model sends a long sequence of writes to the inverter, which can take half a minute or more at the pace the dongle needs — the app used to give up waiting after 30 seconds and tell you the change "did not confirm" even though it went through moments later. It now waits long enough for the writes to actually land (issue #289).

## [0.75.3] - 2026-08-27

### Fixed

- **Forecast chart tooltips are readable in dark mode again.** The solar, consumption and battery charts were still using the default white tooltip box, so the time label (light text in dark mode) vanished against it. They now use the same theme-aware surface as the other charts, so the tooltip follows light and dark mode.

- **The planner's minimum battery level is now explained.** The setting moved out of the Tomorrow tiles into its own panel with a plain-language description of what it does — the overnight charge is sized so the battery never drops below this percentage across the next 48 hours — and the solar prediction tile now says how many days of your history the calibration used (the last two weeks).

## [0.75.2] - 2026-08-26

### Fixed

- **The Battery projection chart now starts at the battery's live SOC.** The forward series only contains full future hours, so the chart's left edge was the END of the first hour — a full hour's drain below the current charge (a graph opening at 48% while the battery sat at 59%). Both lines (solar-only and with-charge) are anchored at the forecast's generation time and the SOC the simulation actually started from, so they meet at "now" and read as diverging from the live value rather than from somewhere below it.

### Internal

- Changelog backfill: the v0.70.2 release shipped the first-party Proxmox VE LXC installer (`scripts/proxmox/create-lxc.sh`, one-command container provisioning with a digest-pinned installer) but the launch entry was never written. Only its follow-ups (the `update` command rename, CI digest check) appear in later release notes.

## [0.75.1] - 2026-08-26

### Fixed

- **The Tomorrow tiles now agree with the charge plan.** "Expected import" and "Expected export" were computed from the solar-only simulation, so with a 6.2 kWh overnight charge recommended the import tile still read 0.3 kWh (the uncharged day's residual) — making the plan look like it cost almost nothing, or the tiles look wrong against the plan's £ figure. When a charge is recommended the tiles now show tomorrow's numbers under the plan: the import tile includes the off-peak window's grid draw (with an "incl. X kWh charge" hint) plus the day's residual, and both tiles are labelled "with charge plan". No plan (or no charge needed) leaves them exactly as they were.

- **The overnight-charge planner no longer buys more grid import than your minimum SOC needs.** The sizing loop only ever grew the ask, and its top-up steps overshot whenever the trough responds faster than linear to the nightly charge — which it does across a multi-night horizon, where each night's charge lifts the next day's starting point (in practice a 2.7 kWh ask landing the trough at 31% against a 20% floor, ~1 kWh of needless import every night). Once the loop holds the floor, the planner now bisects back down to the smallest per-night kWh that still holds it, so the dashed with-charge line hugs your minimum instead of floating well above it.

## [0.75.0] - 2026-08-26

### Fixed

- **History Import Cost box now matches the chart.** The Period Totals box and the Power-page Consumption Report used to fall back to a trapezoid integration of `grid_power` whenever the daily `today_import_kwh` counter was empty, on the assumption that an empty counter always meant a broken-counter firmware. On a working inverter that lets CT-clamp noise (and any brief sub-counter-resolution import) inflate the box by an arbitrary amount while the chart, which never applied the fallback, stayed at the standing-charge-only figure (issue #269, Pete's £3.86 noise case in the screenshot showing £0.5735 on the chart). Both the box and the report now trust the counter alone, so they always equal the chart on every range.

- **The overnight-charge planner no longer pretends a cheap-window charge will hit the minimum SOC.** When the forecast's lowest SOC fell AFTER the off-peak window (evening drain at 17:00–22:00 after a 02:00–05:00 charge, the most common shape), the old analytic "uniform lift" model reported the battery would reach the floor at the time the window ends, even though the intermediate discharge consumed that charge before the trough arrived in the evening. The planner now re-runs the simulation with the proposed kWh injected into every window occurrence, sizes the charge iteratively against the re-simulated post-window trough (capped at what the window and rate limit can physically deliver), and reports the truthful result — including a "still below minimum" caveat when the window physically can't hold the floor. The Apply button now writes the slot target to the level the re-simulation says the battery needs to REACH in the window (clamped to the register's 4–100 % range), so the charge actually runs long enough to survive the day rather than switching off the moment the floor is touched.

- **The Forecast tab's Battery projection chart now shows what the recommended charge actually does.** The existing SOC projection line (solar-only) gains a dashed companion that plots the battery's SOC if the planner's overnight charge is enacted — same horizon, same x-axis, one line per scenario. A caption under the chart names the window and kWh the dashed line represents. The dashed line only appears when the planner returns a `Charge` recommendation; `NoChargeNeeded` and `NoPlan` leave the chart unchanged.

### Internal

- Poll-loop settings reads (the publish-time solar re-stamp and the winter-mode persist) now run on the blocking thread pool like the cycle's own settings load, so a slow or networked settings file can't stall a poll tick.
- The poll-path persists for CT-solar meter baselines (issue #277) and the discharge-floor guard's saved reserve now go through `Settings::update` rather than `load + save`, so a concurrent settings save landing mid-poll can no longer be reverted by the poll's full-struct write (the same lost-update class the Aug-21 sweep eliminated elsewhere; the two poll-loop sites were missed at the time).
- The forecast plan endpoint reconstructs the original hourly inputs (solar per timestamp, consumption per hour-of-day) and re-runs the simulator; matches what the projection already used.
- The planner uses the live snapshot's charge and discharge rate limits as the what-if cap, so its deliverable estimate matches the inverter's actual capability.
- `POST /api/forecast/plan`'s charge recommendation now also carries `observed_min_soc_pct`, `after_min_soc_pct`, and `charge_target_soc_pct`; the old `target_soc_pct` / `projected_end_soc_pct` fields are gone (trough and target were conflated).
- `POST /api/forecast/plan`'s charge recommendation also returns `with_charge_series` (the per-hour SOC when the proposed kWh are injected into every window occurrence), used by the Forecast tab's Battery projection chart.
- The `_48h` test fixture builder became a 3-day forward series to match the production forecast window.

## [0.74.15] - 2026-08-23

### Fixed

- **Saving other settings no longer reverts a tariff you just saved.** A request that didn't touch the tariff (for example just reconnecting to the inverter) could silently overwrite a fresh import or export tariff with an older copy read at the start of the request, if the two happened to land close together. Tariff changes are now only ever written when that request actually included them, so a concurrent tariff save can't be undone.

## [0.74.14] - 2026-08-23

### Fixed

- **All settings-mutating API handlers now persist atomically.** Every handler that previously did `Settings::load()` → mutate one or two fields → `Settings::save()` raced any concurrent writer: two requests touching disjoint fields each saved the full struct from their own stale baseline, so the second save silently reverted the first's change. All handlers now use the transactional `Settings::update` (or `try_update` for validation-heavy paths), which holds the settings lock across the whole read-modify-write. Concurrent-race regressions pin the property for `set_alerts` × `set_auto_winter`, `set_load_limiter` × `set_temperature_limiter`, and `update_settings` × `update_settings`.

- **A rejected `POST /api/settings` no longer persists part of the request.** Validation previously ran inside the save closure, which cannot abort the save — a request with a valid `host` plus an invalid `octopus_gas_unit` returned 400 but had already written the host change to disk. `Settings::try_update` now discards the partially-mutated settings on a validation error, so a rejected request is all-or-nothing: 400 and disk untouched.

- **`set_mode` no longer consumes the discharge-schedule backup before the inverter confirms the restore.** Same bug class as the earlier `set_timed_export` fix, missed in the identical Timed-restore path: the #137 backup was cleared from disk before the slot-restore writes were confirmed, so a rejected register write silently destroyed the user's saved schedule with no retry possible. The backup now survives a rejected write and the handler returns a 502 telling the user to retry.

- **Saving solar array sizes no longer flickers the live percentage for minutes.** Changing the rated kWp while a poll cycle was still draining control writes was clobbered by the snapshot publish that followed, reverting the Solar page's "% of max" until the next cycle finished minutes later. The publish step now re-stamps solar fields from the latest saved settings so the new capacity takes effect immediately.

- **Winter-mode background saves no longer revert your solar array sizes.** The winter-mode persist path wrote back the poll loop's stale settings snapshot, silently undoing a concurrent save that touched a different field like rated kWp. It now updates only the two winter fields under the settings lock so other fields are preserved.

### Internal

- `Settings::update` returns the closure's payload (the post-mutation snapshot), so handlers capture post-save state for logging/follow-up actions under the lock instead of re-loading from disk and racing a concurrent writer. New `Settings::try_update` variant aborts the save when the closure returns `Err`. The `set_agile`/`set_charging_mode`/`update_settings` post-save follow-ups (cached-agile-action queueing, EVC field sync, log message) all use closure-captured snapshots.
- `Settings::update` no longer touches the file when the closure made no changes, avoiding mtime and backup churn on steady-state winter-mode polls. The winter persist also fast-paths the common no-change case without taking the lock.
- `publish_snapshot` was extracted from the poll loop and now moves the snapshot into the WebSocket broadcast instead of cloning it, saving an allocation every 5 s poll.

## [0.74.13] - 2026-08-22

### Fixed

- **Discharge slots with no per-slot floor now display the battery reserve, not the charge target.** When a discharge slot was enabled but had no per-slot floor register value (HR 272/275 = 0, or the extended schedule block wasn't polled), the decoder fell back to the global charge target. Since the 0.74.11 fix reports the effective 100 ("no limit") when the charge-target flag is off, that made an unconfigured discharge slot display "100%" — reading as "discharge to 100%", and tempting a "correction" that writes the never-discharge floor on extended-slot models. An unconfigured slot now displays the battery reserve: discharge outside slots stops at the reserve, so that is the honest value for "discharge until". Matches GivTCP's first-party model, where slots carry times only and the only discharge-floor entity is the battery reserve. Configured per-slot floors are unaffected.

### Internal

- Decoder unit tests: the reserve-fallback regression (flag-off AC-coupled with stale HR 116) and a documentation pin for the three-phase path, where discharge slots 1-2 are wholesale re-decoded from HR 1118-1121 after the fallback (placeholder floor, pre-existing quirk — deliberately documented, not fixed).
- E2E regression: seeding the mock registers directly (reserve 25, slot times set, per-slot floors zeroed) and asserting the snapshot reports the reserve as the slot's floor.

## [0.74.12] - 2026-08-22

### Fixed

- **Mode POSTs omitting `soc_reserve` no longer reset the battery reserve to 4%.** The mode endpoint defaulted an omitted `soc_reserve` to 4 and every mode command writes the SOC-reserve register (HR 110) unconditionally, so any client re-posting a mode without the field silently dragged the reserve down to 4% — same omit-default clobber class as the 0.74.10 charge-slot fix. An omitted field now preserves the snapshot's configured reserve; explicit values always win.

- **Discharge-slot POSTs omitting `target_soc` no longer replace the configured floor with 100.** On extended-slot models (Gen3/AIO) the handler defaulted an omitted `target_soc` to 100 ("never discharge") and wrote it to the per-slot floor registers (HR 272/275), silently neutering a configured discharge floor when a client re-posted the slot without the field. An omitted field now preserves the snapshot's per-slot floor for enabled slots with a real configured value (4-99); explicit values always win, and the 100 default remains for slots with nothing configured.

### Internal

- E2E regression tests for both omit-preserve paths: arm a non-default value, re-post without the field, assert the register echoes the configured value (HR 110 / HR 272). Mode tests now send explicit `soc_reserve` so they are hermetic against reserve changes from other tests.

## [0.74.11] - 2026-08-22

### Fixed

- **Charge target now reports the effective value, not a stale register.** On flag-gated models (AC-coupled, Gen1/Gen2) the decoder published raw HR 116 into `target_soc` even when the charge-target enable flag (HR 20) was off — so sending 100 ("no limit", which clears the flag) left the GUI showing the old 99 and re-saving the slot echoed that stale 99 back as an explicit target, re-arming it. The decoder now reports the effective 100 when the flag is off; HR 116 is only surfaced when it is actually armed. Extended-slot models (AIO, Gen3+) are unchanged.

## [0.74.10] - 2026-08-22

### Fixed

- **Charge slot POSTs omitting `target_soc` no longer disarm an armed charge target.** The endpoint defaulted an omitted `target_soc` to 100 ("no limit"), which cleared the charge-target enable flag and left the armed target SOC (HR 116) inert — the inverter then charged to full inside the slot window. Any client re-posting the slot without an explicit target (the field report caught an automated re-post after a poll blip) now preserves the snapshot's currently armed target when it is unambiguously 5-99%. Explicit values always win; an explicit 100 keeps GivTCP-compatible "no limit" semantics; omitting with nothing armed keeps the old default.

### Internal

- GUI Playwright regression tests for the charge-slot target SOC: arming 99 via the slider then re-posting the slot without `target_soc` preserves HR 116=99; explicit 100 never writes HR 116; omitted with nothing armed keeps the no-limit default.

## [0.74.9] - 2026-08-21

### Fixed

- **Concurrent settings saves can no longer silently drop each other's changes.** The poll loop and the API both read-modify-write the settings file, and a save from one could overwrite a field another had just written — e.g. an adaptive-charge baseline or a discharge-limiter state could be lost when a control request saved at the same moment. Settings writes are now transactional: the whole read-modify-write happens under one lock, so concurrent writers can't clobber each other's fields.

### Internal

- The Proxmox LXC helper's pinned installer digest is now checked in CI, so a change to `install.sh` without updating the digest fails the build instead of failing at container-creation time.
- The E2E suite's port-cleanup no longer depends on `psmisc` (`fuser`); it falls back to a self-contained `/proc` scan on minimal containers.
- Two E2E specs replaced hand-rolled wall-clock deadline loops with Playwright's `expect.poll`, removing a CI flake source.
- AGENTS.md now documents the TDD workflow (RED test first, concurrent tests for race bugs, never neuter a RED test).

## [0.74.8] - 2026-08-21

### Fixed

- **Solar readings no longer drop to zero when a configured solar CT meter stops responding for a cycle.** The CT-authority path previously treated an unreadable meter as a reading of 0 W, discarding the inverter's own valid PV registers for the duration of the transient outage. Now the CT sum only overrides the register-derived solar when every configured meter was actually read that cycle; a genuine meter zero still applies.
- **The discharge floor guard now writes the correct SOC-reserve register on three-phase devices.** It wrote the single-phase register (HR 110) unconditionally, so on three-phase/HV hardware the floor guard's writes were silently misapplied. All floor-guard writes now go through the same device-type-aware selection every other pause path uses.
- **Timed Export no longer loses your saved discharge schedule if the restore writes are rejected.** Enabling Timed Export with a backed-up schedule used to consume and clear the backup before the restore writes were confirmed — an inverter rejection destroyed the backup. The restore batch is now awaited: the backup is only cleared after the inverter accepts the writes, a rejection returns a clear error with the backup kept, and enabling without any inverter data yet returns an error instead of guessing the register layout.
- **Snapshots can no longer freeze for minutes when many control operations queue at once.** The poll loop's write drain took the entire pending queue every cycle despite a comment promising a bounded drain; each batch costs seconds of write gaps, so a burst of queued operations froze live updates. The drain is now capped at 8 batches per cycle, bounding the freeze to roughly a minute while still making progress.
- **Concurrent update checks no longer trigger parallel GitHub API calls.** The on-demand refresh decision was made outside the lock, so a burst of simultaneous requests each spawned its own fetch — risking the unauthenticated 60/hr rate limit. Exactly one concurrent request now wins.
- **Turning off update checks now hides the release banner immediately** instead of keeping the cached version info until the next reload.
- **Discharge floor settings can no longer diverge from the saved file on a failed write.** The endpoint mutated the live config before persisting; the save now happens first and the live state only swaps in on success.
- **A failed Cosy mode change no longer reverts a newer selection.** If you changed the mode again while the first request was in flight, the failure handler used to snap the dropdown back to the pre-first-change mode. A failure now only reverts when you haven't chosen a newer mode since.

- **Phantom low-wattage solar or home readings from glitching CT meters are suppressed.** The meter-total derivation fallback (issue #243) previously replaced a reported total of 0 with the sum of per-phase registers unconditionally — small garbage values from the dongle's known glitch mode passed the sanitizer and surfaced as tens of watts of phantom power. The derivation now requires live phase voltage, which a meter genuinely producing phase power always reports.

### Changed

- Device classification (AC-coupled / direct charge limit / three-phase limit models) is now a single source of truth in `deviceCapabilities.ts`, shared by all Control page sections — the adaptive-charge sliders and the charge-limit registers can no longer disagree for unlisted device codes.

### Internal

- Regression tests for the battery breaker voltage-collapse alert (#272): trigger signature, non-trigger paths, and debounce/reset behaviour.
- INSTALL.md Dockerfile example updated to `node:24` to match the real Dockerfile and CI.

## [0.74.7] - 2026-08-20

### Fixed

- **The Status page's distribution wheel no longer emits phantom spokes when the home busbar is idle.** When the home was reading below the noise floor (sub-20 W) but the battery was charging from solar, the diagram clamped the solar→home spoke to the noise value itself — emitting up to 20 W of spoke that the inverter says isn't there. On AC-coupled systems with a CT-mismatch the spoke would visibly overshoot the solar reading (e.g. 234 W + 160 W of spokes for a 370 W solar value, as @Jet-bundle reported on issue #275). When home is idle the diagram now emits no home-direct spoke at all; any solar surplus routes through the export spoke instead.

### Internal

- Frontend build stage and CI moved to Node 24 (Dockerfile + ci.yml).
- Resolved Dependabot advisories: dompurify 3.4.12 → 3.4.14, js-yaml 4.3.0 → 4.3.1, plus brace-expansion 5.0.9 and nanoid 3.3.18.

## [0.74.6] - 2026-08-20

### Fixed

- **Solar readings now come from the CT meters everywhere.** Overview, the Status wheel, and Solar Arrays all showed "solar power", but measured it at different points — the inverter's own PV telemetry versus the CT meter — so they could drift apart for a minute before agreeing again. On AC-coupled setups the CT clamp is the authoritative reading (it matches the inverter's own display), so all solar figures now take their value from the solar CT meters and agree by construction. (fixes #277)
- **The distribution wheel's dots no longer pop back in at path start.** Fading the dots at the wrap point fixed the visible jump, but the reappearance could still read as sudden — the eye catches appearances faster than disappearances, so a symmetric fade ramp doesn't look symmetric. The fade-in window is now 400 ms (double the 200 ms fade-out), which smooths the restart. (issue #276)

## [0.74.5] - 2026-08-19

### Fixed

- **The distribution wheel's moving dots no longer snap back to their start.** The dot always jumped from the end of its path back to the beginning between loops — harmless while the endpoints hid behind the node circles, but the recent spacing fix moved that jump into open space where it flickered visibly. The dot now fades out over the last 200 ms of its travel and fades back in over the first 200 ms, so the loop closes while it's invisible. The whole wheel also runs at a calmer pace: base speed is down by a third, and the short spokes into and out of the Home node run slower still so the centre no longer reads as rushed. (issue #276)

## [0.74.4] - 2026-08-19

### Fixed

- **The Status page's distribution wheel now adds up.** When solar was feeding both the home and the battery at the same time, the spokes left solar summing to more than the inverter's solar reading — 8 kW of spokes for 5 kW of generation. The home-direct `solar` spoke is now reduced by whatever the battery is taking from solar, the battery discharge's home-direct portion is the residual after solar covers what it can, and the export spoke is computed off the uncapped solar surplus so it still fires correctly. Idle-house carve-outs keep the existing full-wattage `solar → home` spoke when the house is genuinely idle. (issue #275)

## [0.74.3] - 2026-08-19

### Fixed

- **Remote connections no longer drop every ~30 seconds.** The WebSocket keepalive treated a client that had sent nothing for 30 seconds as dead and disconnected it — but a browser never sends anything on its own, it only receives updates, so a remote session (where broadcasts can be sparse) was being kicked to a reconnect roughly every 30 seconds, briefly blanking the page. The server now sends a WebSocket Ping first and waits ten seconds for a reply before giving up: every WebSocket stack answers Pings automatically, so a live-but-quiet connection stays open, while genuinely dead connections are still cleaned up. (issue #274)

## [0.74.2] - 2026-08-19

### Fixed

- **Overnight phantom generation on the Solar page for CT-metered arrays.** On AC-coupled systems where the panels are measured by a CT clamp, a few watts of the inverter's own standby draw after dusk (one reporter saw 16 W) was being shown as generation on the Solar page's array cards. Meter-sourced arrays now use the same 20 W noise floor as the Power page, so darkness and standby draw read as 0 W. A reversed clamp reading negative is still shown as positive output. (issue #273)

## [0.74.1] - 2026-08-18

### Fixed

- **The History page's Today import cost is now accurate.** The cost engine builds each day's import cost by walking the daily import counter reading-by-reading and pricing every increment at the tariff rate in effect at that moment. The earlier fix (0.71.10) corrected multi-day ranges, but a single-day range — most visibly "Today" — still dropped whatever energy was imported between local midnight and the app's first reading of the day (a short overnight gap while the app wasn't polling). That overnight import is now credited at the reading's tariff slot when the gap is four hours or less, so a day-only view matches what a multi-day window contributes for the same day. Longer gaps still get zero credit, so the safety net for genuine outages is unchanged. (issue #269)

## [0.74.0] - 2026-08-18

### Added

- **Developer-only Discharge Schedule Minimum SOC guard.** When enabled in Developer Controls, the app temporarily raises HR110 (Minimum SOC) to a configured floor while any inverter discharge-slot window is active, then restores the previous reserve outside the window. It follows the inverter's existing schedule times, handles midnight-crossing and multiple slots, persists the pre-window reserve across restart, and never changes the selected battery mode.

### Removed

- **The Discharge Cutoff SOC control has been removed.** The setting wrote HR114, whose behaviour GivEnergy does not document and whose own GivTCP reference implementation never enforces — every battery floor behaviour (Eco self-consumption gating, mode transitions, "shallow charge") runs on HR110, the Minimum SOC. No confirmed functional difference between the two registers could be established, so the control — slider, `/api/control/discharge-cutoff` endpoint, HR114 decode and encoder command — was removed rather than kept with an unverifiable claim. Minimum SOC remains the one supported battery floor.

## [0.73.0] - 2026-08-17

### Added

- **A tripped battery breaker now raises the Battery Connection Lost alert.** When the DC breaker between battery and inverter trips, the battery keeps talking to the app and state of charge stays put, so until now nothing looked wrong. The app now compares the voltage the inverter sees against the voltage the battery itself reports: if the inverter-side reading collapses while the battery's own stays healthy, you get an alert naming the suspected breaker and another when voltage returns. It rides the existing Battery Connection Lost toggle, needs no new settings, and stays quiet when the whole battery stack goes offline (the per-battery alert already covers that). (issue #272)

## [0.72.0] - 2026-08-16

### Added

- **The app now tells you when a battery drops off the network.** If a battery stops answering — switched off at the unit, comms unplugged — you get a Battery Connection Lost alert, and another when it comes back. Works per battery, rides the existing alert channels, and is on by default under the Battery Connection Lost toggle in Settings. (issue #272)

## [0.72.1] - 2026-08-16

### Fixed

- **The Power page no longer says "Generating" when the panels are producing nothing.** The Combined PV tile's status word was fixed text rather than being derived from the live reading, so it read "Generating" even at night. At dusk the PV meters pick up a few watts of the inverter's own standby draw (a 16W reading in the report), which also lit the tile up as if the panels were working. The tile now follows the same noise threshold as the energy-flow diagram: real production says "Generating", standby draw and darkness say "Idle" with the value shown as 0W. (issue #273)

## [0.71.11] - 2026-08-14

### Fixed

- **Small dashboard styling details are now cleaner.** The Today summary no longer repeats “Today” in the Solar tile, the Power page now says “Generating”, and the update switch stays aligned beside its wrapped description. Energy-flow dots also keep clear of the battery and grid circles instead of appearing on top of them. (issue #271)

## [0.71.10] - 2026-08-13

### Fixed

- **Daily import cost on the History page is now accurate for past days, not just today.** The cost series is built by walking the `today_import_kwh` counter at native reading resolution. When it crossed a local-midnight boundary with a short gap (the normal case — last reading before midnight, first after), the energy accumulated during that gap was silently dropped. Today's figure was unaffected because no midnight had been crossed yet, but every previous day lost a small amount, compounding into a noticeable undercount over multi-day and week-long ranges. The walk now credits energy accumulated during short overnight gaps (up to 4 hours), priced at the reading's tariff slot. Longer gaps still get zero credit to avoid mispricing a large unknown chunk at a single rate. (issue #269)

## [0.71.9] - 2026-08-12

### Fixed

- **The dashboard no longer shows frozen energy-flow animations as live data when the browser loses its connection to the app.** If a phone or remote browser drops off the network — for example when Tailscale disconnects — the dashboard now clears the last reading, shows the connection-lost state, and reconnects automatically once the route returns. (issue #262)

## [0.71.8] - 2026-08-07

### Fixed

- **Timed Export mode can no longer be left armed with no discharge slots set.** In that state the battery would sit idle or export unchecked. The Timed Export button now stays locked until you've configured at least one discharge slot; clearing the last slot while Timed Export is on drops you back to Eco; and if the bad state ever appears after a restart or a cloud-side change, the app notices and disarms it on its own.

- **Agile Tariff mode no longer stalls the live data feed.** Once Agile had fetched its price data, a lock in the polling loop could seize up and leave the dashboard frozen on stale readings — which was most of the time whenever Agile was in use. Live updates now keep flowing.

### Changed

- **Switching Agile region or price source no longer drops the inverter connection.** Changing those settings used to force a full reconnect that left a gap in your live data; the app now picks up the new settings on the next poll without disconnecting.

## [0.71.7] - 2026-08-06

### Fixed

- **The inverter clock now syncs in local time, so charge and discharge slots fire when you expect.** Sync Clock was writing UTC to the inverter, which shifted every timed slot by your timezone offset — an hour off during British Summer Time, for instance. Slots now line up with your local clock.

- **Phantom solar power no longer shows up overnight.** A dark PV string can hold a residual open-circuit voltage while the inverter's MPPT reports a small idle current, which read as a few watts of generation after dark. Those idle readings are now zeroed, so overnight solar sits flat. (issue #261)

### Changed

- **The Proxmox LXC update command is now just `update`, matching other community helper scripts.** New containers use `pct exec <container-id> -- update` in place of `home-energy-manager-update`. Containers created before this change keep working as they are — the old command still updates the app. (issue #254)

## [0.71.6] - 2026-08-05

### Changed

- **Adaptive Charge now spells out that its "Low SOC" is a charge-rate trigger, not a discharge floor.** A caption under the field explains that it only switches the charge rate and never stops discharge, and points you to the slot Target SOC or Discharge Cutoff SOC when you actually want to cap how low the battery drains. (issue #256)

## [0.71.5] - 2026-08-05

### Changed

- **Maintenance release.** Internal reliability and test coverage were expanded across inverter polling, tariff synchronisation, weather parsing, update checks, and alerts.

## [0.71.4] - 2026-08-04

### Changed

- **The install guide now covers migrating from a desktop install to Docker.** If you're moving from Windows, macOS, or Linux to Docker, there's a step-by-step section showing which files to copy (`settings.json` and `history.db`) so your settings and energy history carry over. (issue #250)

- **The Windows NSIS `.exe` installer is no longer listed on the release page.** The MSI installer remains the recommended Windows download. The NSIS build still compiles for anyone who builds from source, but it won't appear as a downloadable asset on GitHub releases.

## [0.71.3] - 2026-08-04

### Changed

- **The "new version available" check now runs immediately when the app opens, rather than waiting up to 30 seconds.** The banner appears sooner after launch, and each check fetches fresh data from GitHub instead of relying solely on a cached result. It's rate-limited to once per minute so it stays well under GitHub's request ceiling.

## [0.71.2] - 2026-08-04

### Fixed

- **Battery pause and resume now tell you exactly what went wrong instead of silently failing.** When the inverter rejects a setting during pause or resume — which happens on some Gen3 dongles — you now see which setting couldn't be applied and can retry, rather than waiting for a timeout. (issue #245)

- **Eco mode now sticks on Gen3 inverters.** Switching from Timed Export to Eco used to leave stale discharge schedules that the Gen3 firmware re-armed, bouncing the battery back into export mode. Eco now clears the export schedule and discharge slots together so it holds. (issue #248)

- **All battery mode buttons now show "Applying…" until the inverter confirms the change.** Eco, Timed Charge, Timed Export, and Timed Discharge stay visibly in progress while the inverter applies the write, with a clear error if confirmation never arrives — matching the Quick Actions.

## [0.71.1] - 2026-08-03

### Fixed

- **Home consumption no longer shows as a brief negative value when the app starts up.** Right after a reboot the inverter sometimes hasn't populated its house-load reading yet, which could make the dashboard display negative home use for the first few seconds until real data arrived. The app now treats any such transient as zero instead. (issue #247)

## [0.71.0] - 2026-08-03

### Added

- **The app now lets you know when a new release is available.** A small dismissible banner appears under the header (and a version line in Settings) when a newer build is published on GitHub, with a link straight to the release page. It only checks periodically and only contacts GitHub with your IP address — no usage data is sent — and you can turn the check off entirely in Settings if you'd rather it never reach out.

## [0.70.2] - 2026-08-02

### Added

- **Proxmox VE users get a one-command LXC installer.** Run the helper script on your Proxmox host and it creates a dedicated, unprivileged container with sensible defaults (1 core, 1 GB RAM, 4 GB disk — all overridable), installs Home Energy Manager, and starts it on port 7337. The installer it downloads is digest-pinned, so the script fails rather than installing anything that doesn't match. *(Entry backfilled 2026-08-26 — the feature shipped here but was never recorded; only its follow-ups were.)*

### Changed

- **Buttons and selected controls now use one consistent cyan highlight.** Control, Settings, History, and the other app pages share the same accessible accent in dark and light themes, while colours that identify battery and energy data remain distinct.

### Fixed

- **Battery quick actions now show progress until the inverter confirms each change.** Pause Discharge, Resume Discharge, Force Charge, Force Discharge and both force-stop actions remain visibly in progress while their Modbus writes are being applied, with a clear error if confirmation never arrives. The renamed Pause Discharge action makes clear that Eco Paused holds stored energy while still allowing solar or scheduled grid charging. (issue #245)

- **Force Charge and Force Discharge can no longer be started together.** The opposite action is disabled while one is active or being applied, and direct API requests are rejected until the active force action has been stopped, protecting the settings needed to restore the inverter afterwards.

## [0.70.1] - 2026-07-31

### Fixed

- **Solar arrays linked to an external meter no longer show 0 W when the meter reports power only in its per-phase readings.** The app now uses available phase readings when the meter's total is empty, while preserving a valid reported total. (issue #243)

- **External-meter apparent power and power factor are now decoded correctly.** Values from affected meter models no longer appear negative or ten times too large because of incorrect sign or scaling handling.

## [0.70.0] - 2026-07-30

### Added

- **The History page now shows the total energy and cost for the selected period.** Each tab (Battery, Solar, Grid, Home, Cost) displays additive totals for exactly the range you're viewing, so you can read off figures like total solar generated this month or total grid exported over the last week. Totals come from the inverter's own daily energy counters (matching the portal) and fall back to power integration for devices whose counters stay at zero. (issue #237)

### Fixed

- **Hybrid HV Gen 3 inverters that carry their live readings in the single-phase register bank no longer show an all-zero dashboard with false grid-loss and low-temperature alarms.** A subset of 0x81xx firmware exposes PV, grid, load and temperature data in IR(0-59) while leaving the IR(1000+) bank at zero; the app now reads both banks, detects which one is live, and keeps the valid readings instead of letting the empty bank overwrite them.

## [0.69.0] - 2026-07-29

### Fixed

- **Hybrid HV Gen 3 inverters now report complete and stable live data.** The 6, 8, and 10 kW models correctly show their rated power, high-voltage battery, solar, grid current, EPS output, operating limit, outage, trip, and battery-temperature readings without valid values being rejected or divided incorrectly.

- **Transient dongle failures no longer leave Hybrid HV systems missing batteries, meters, or core readings.** Critical telemetry is retried before publishing, optional settings and warnings retain their last good values, and battery-stack discovery retries safely after an unsuccessful startup scan.

## [0.68.0] - 2026-07-28

### Added

- **Adaptive Charge automatically protects daytime battery SOC while preserving solar export.** Configure time periods with preferred and low-SOC recovery charge rates; the app restores the previous manual limit outside those periods and suspends itself for Auto Winter. Supported single-phase inverters also gain a separate hard Discharge Cutoff SOC for timed modes. (issue #234)
- **Inverter temperature protection can pause battery discharge before the inverter overheats.** Set separate pause and recovery temperatures with confirmation readings to prevent rapid cycling. Protection overrides timed and forced discharge while hot, then returns to normal Eco after cooling. (issue #236)

### Fixed

- **Load Discharge Limiter recovery and manual overrides now behave predictably.** Recovery remains visibly active until Eco is restored, leaving the activation window cannot strand the battery paused, and the Quick Action explicitly disables an active limiter before unpausing. (issue #236)

## [0.67.4] - 2026-07-27

### Fixed

- **Octopus cost graph pop-outs now keep the date readable.** Tooltip labels use the app’s high-contrast theme text instead of Recharts’ low-contrast default, so the selected date is clear in dark and light mode.

## [0.67.3] - 2026-07-26

### Fixed

- **Octopus graph axes are easier to read.** Date, value, and unit labels now use bold, high-contrast, theme-aware text so they remain clear in both dark and light mode. (issue #232)

### Documentation

- **Linux source-build requirements now match the release environment.** The build guide lists the desktop tray and AppImage development packages needed to create Linux bundles locally.

## [0.67.2] - 2026-07-23

### Fixed

- **Daily Telegram and HTML reports now show grid import and export the right way round.** Import costs, export income, net cost, self-sufficiency, tariff breakdowns, and peak grid figures now follow the same power-direction convention as the rest of the app.

## [0.67.1] - 2026-07-23

### Fixed

- **Read-only links no longer permanently hide the Control and Settings panels.** Read-only mode now lasts only for the current browser tab, and upgrading automatically clears the old saved state so normal navigation returns. (issue #230)

## [0.67.0] - 2026-07-21

### Added

- **The desktop app can now minimise to the system tray.** A tray icon with Show and Quit entries is always present, and two new Settings toggles let you keep the app running in the background: "Minimise to Tray" hides the window to the tray when you close it instead of quitting, and "Start Hidden in Tray" launches the app quietly in the tray — handy alongside Start on Login. (issue #217)

## [0.66.4] - 2026-07-20

### Added

- **Windows releases now include a Microsoft Store submission package.** The release workflow builds an unsigned MSIX alongside the existing MSI, allowing the Store to apply its trusted signature without changing the direct-download installer.

### Changed

- **The Status page makes better use of wide screens.** On landscape displays the energy-flow diagram now sits beside the summary and battery panels instead of stacking above them, so the whole page fits without scrolling.

## [0.66.3] - 2026-07-20

### Fixed

- **One-hour History charts keep a readable time axis after startup.** The selected hour now stays fixed when only a few recent readings exist, instead of repeating the same minute label across the axis. (issue #216)

## [0.66.2] - 2026-07-20

### Fixed

- **Start on Login now works in installed desktop builds.** Auto-start permissions now apply to the embedded local dashboard address used by packaged apps, not only the development window. (issue #215)

- **Desktop development starts correctly from Windows terminals.** The setup hook no longer uses environment-variable syntax that Windows Command Prompt rejects.

## [0.66.1] - 2026-07-20

### Fixed

- **Start on Login can now be enabled and disabled in the Windows desktop app.** The desktop permissions now allow both the standard auto-start integration and its Windows Startup-folder fallback. (issue #215)

## [0.66.0] - 2026-07-19

### Added

- **The Octopus panel can now be hidden from the bottom navigation.** When an Octopus API key is configured, an "Octopus" toggle appears under Settings → Panel Visibility alongside the other panels, so the tab can be hidden without removing the integration. (issue #212)

- **Zoom controls are now available in the desktop (Tauri) window.** Use Ctrl+= / Ctrl+- to zoom in and out, and Ctrl+0 to reset — matching standard browser behaviour.

## [0.65.0] - 2026-07-19

### Added

- **Grid import and export can now be compared using the inverter's cumulative daily energy totals.** The Grid tab in History includes a new “Grid Energy Today (kWh)” chart, avoiding the inaccuracies that can arise from integrating five-minute average power readings. (issue #199)

- **Octopus API setup now links directly to the personal API access page.** Use “Get your Octopus API key” in Settings to open the Octopus page where the key is available. (issue #212)

## [0.64.1] - 2026-07-18

### Changed

- **Minimum battery reserve is easier to fine-tune at lower levels.** The Minimum SOC control now uses a logarithmic scale, giving commonly used low reserve percentages more room on the slider while retaining the full 4–100% range. (issue #213)

## [0.64.0] - 2026-07-18

### Added

- **Octopus summaries can now be exported for sharing and auditing.** Download the selected period directly as CSV or PDF with billing, every dashboard graph, HEM comparison, and missing-interval details. The dashboard also adds daily/monthly cost and export-income graphs, with detailed tables moved below the charts. (issue #212)

## [0.63.0] - 2026-07-17

### Added

- **Octopus history now estimates supplier costs from the tariff that was active at the time.** The Octopus dashboard includes VAT-inclusive import costs, export income, standing charges, and monthly/yearly summaries. Gas costs are only calculated when the user confirms that Octopus returns kWh; cubic-metre readings remain usage-only rather than producing a misleading estimate. (issue #212)

- **The Octopus dashboard now compares supplier import/export totals with HEM and highlights missing supplier intervals.** Daily differences make it easier to audit inverter readings against settlement data, while completeness cards and per-day gaps distinguish delayed or absent half-hour readings from genuine energy differences. (issue #212)

### Changed

- **Quick Action durations are easier to set across short and long periods.** The duration slider now uses a logarithmic scale with five-minute increments, providing finer control for short actions while still reaching 24 hours; its default is now one hour.

### Fixed

- **Historical Economy 7 tariffs now use their correct Octopus day and night prices.** E-2R tariffs are matched using an editable night-rate window in Settings, defaulting to 00:30–07:30 Europe/London, instead of being reported as unsupported. (issue #212)

## [0.62.0] - 2026-07-17

### Added

- **Octopus Energy smart-meter data now has its own optional dashboard.** Add your Octopus account number and API key in Settings to see supplier-recorded electricity imports, electricity exports, and gas usage from the last seven days through to your full available history, including selected-period totals and separate cumulative graphs. Recent readings appear first while older data fills in safely in the background, and the Octopus tab stays hidden until the integration is fully configured. (issue #212)

## [0.61.4] - 2026-07-16

### Changed

- **Updated desktop logging and build tooling.** The Tauri logging plugin, macOS Intel Tailwind CSS compiler, and TypeScript ESLint tooling now use their latest compatible releases.

## [0.61.3] - 2026-07-15

### Fixed

- **Grid amps now line up with the grid watts shown on the energy diagram.** When a grid CT meter is selected, the diagram derives amps from the displayed grid power and voltage so low-power or reactive-current meter quirks no longer show impossible combinations like a few watts beside more than an amp. (issue #201)

## [0.61.2] - 2026-07-15

### Fixed

- **Consumption Reports now carry their cost totals into the exported report.** The report window and CSV now use the same cost-aware data shown on the Power page, including the fallback pricing used when an inverter leaves its import/export counters at zero. (issue #200)

- **Consumption Report charts print more reliably from Firefox.** The circular summary charts are now drawn as print-friendly SVG instead of CSS background gradients, and opening the report no longer immediately launches print preview; use the new “Print / save as PDF” button when you’re ready. (issue #200)

- **Grid amps are steadier on EM115 and near-idle meter setups.** The energy diagram no longer falls back to stale phase-current readings when the configured grid meter is reporting little or no real power, so the grid node avoids misleading current values. (issue #201)

### Changed

- **Release builds now publish a Docker image as well as desktop installers.** Tagged releases push the container image automatically, making headless installs easier to track by version.

## [0.61.1] - 2026-07-14

### Fixed

- **Tariff prices now show to three decimal places so sub-penny rates aren't rounded away.** Half-hourly Octopus Agile prices, the daily report's per-window and standing-charge lines, the Power page standing-charge readout, and the Settings rate fields previously displayed to one or two decimals, so a rate like 12.345p showed up as 12.3p. Pound amounts still round to two decimals as before.

## [0.61.0] - 2026-07-13

### Added

- **The History page now offers a single "Export all" button that downloads one combined CSV across every tab.** The previous per-tab export buttons are kept for users who only want one section's columns. (issue #199)

### Fixed

- **The History page header no longer overflows on phones.** The page-back, older / date / newer paging, and CSV / Export all buttons now stack cleanly into rows on narrow viewports instead of clipping off the right edge. (issue #199)

## [0.60.2] - 2026-07-11

### Changed

- **Updated build tooling.** Two development/build dependencies (the ESLint React-Refresh plugin and the macOS ARM Rolldown native binding) were bumped to their latest patch releases. No user-facing behaviour changes.

## [0.60.1] - 2026-07-11

### Fixed

- **The History temperature chart now makes outdoor comparisons clearer.** The former “Battery − Ambient” chart is now labelled “Battery − Outdoor (Δ°C)” and explains that a 0°C value means the battery and Open-Meteo outdoor temperatures matched, not that either sensor recorded freezing. (issue #198)

## [0.60.0] - 2026-07-09

### Added

- **The Solar Power Today chart now holds a steady top scale based on your panel capacity.** The graph tops out at your larger PV array's rated watts, so the line no longer rescales and jumps around as generation rises and falls through the day. Enter a rated kWp for your PV strings in Settings to enable it. (issue #192)

- **The energy wheel shows solar as a percentage of capacity, and the PV2 card finally matches its graph.** A live percentage now sits next to the solar kW figure so you can see how close you are to peak output, and the PV2 array card uses the same blue as its chart line instead of a hard-coded amber. (issue #192)

- **The energy wheel shows grid amps instead of grid frequency.** The grid node now reads volts and amps (for example 241V/12A) rather than volts and hertz, so you can see how close you are to your fuse limit at a glance. It finds your grid CT automatically — three-phase systems use the built-in grid CT, and AC-coupled systems use your first external clamp — with a Settings option to point it elsewhere if your wiring differs. (issue #192)

### Fixed

- **Fixed the grid line vanishing or reading low while the battery discharges.** When the battery was powering the house and the grid was also importing to top it up, the red grid-to-home line could disappear entirely or under-report the import. It now always reflects the real grid draw. (issue #192)

## [0.59.1] - 2026-07-09

### Fixed

- **Auto-Discovery now starts disabled unless you explicitly turn it on.** Fresh installs and older settings files no longer opt into LAN scanning after repeated connection failures, avoiding surprise network scans or accidental dongle IP switching while the remaining connection-drop report is investigated. (issue #191)

- **Cosy and Agile charging modes no longer fight each other on startup.** Choosing Cosy now clears any stale Agile mode, and Agile will not overwrite Cosy charge slots on Gen2 Hybrid and other single-phase inverters, so the app should stop flipping the Charging Mode selector back to Agile and leaving charging disabled. (issue #191)

## [0.59.0] - 2026-07-07

### Added

- **Solar arrays now show their output as a percentage of rated peak capacity (kWp) on the Solar page.** When you enter a PV1 or PV2 nameplate rating in Settings, the Solar page surfaces a "Solar Arrays" card showing each string's live power, today's energy, and a progress bar to its rated maximum. A CT-meter labelled array (AC-coupled) appears the same way with its live power and rated kWp — no per-day counter is shown since CT clamps only expose cumulative totals. The section appears only when at least one array has a rated capacity configured. (issue #110)

- **PV1 and PV2 % of rated are stored in the history database.** Every poll cycle now stamps `pv1_pct` and `pv2_pct` — computed as `power_w / (rated_kw × 1000) × 100` — into the readings table alongside the existing energy counters. A "PV % of Rated (kWp)" chart tab on the History → Solar tab makes the data explorable over time. (issue #110)

- **Settings now stores rated kWp for PV1, PV2, and any number of external CT-meter arrays.** The PV1/PV2 kWp fields accept 0–100 kWp and clamp negative input to 0 on save. CT-meter arrays are added with a named label, a Modbus address (0x01–0x08), and a rated kWp. All values persist across restarts via the existing settings JSON. (issue #110)

## [0.58.0] - 2026-07-06

### Added

- **The EV charger node on the energy diagram now shows a running total of kWh for the current charging session.** The figure counts up in real time while the car charges, then stays on screen after the session ends so you can read the final total. It clears automatically the next time the cable is unplugged and plugged back in, ready for the next session. (issue #189)

## [0.57.2] - 2026-07-06

### Fixed

- **The home node no longer carries a "Net" label or a "Gross" sub-label added in v0.57.1.** The v0.57.1 release introduced a unit label ("Net") and an optional "Gross X kW" sub-label on the home node, intended to disambiguate the busbar-sensed net reading from the total consumption when an EV is drawing. In practice the labels added visual noise to a node the user reads at a glance: the kW value is the busbar reading (which already excludes the EV), and the "Gross" was redundant. The home node reverts to its v0.57.0 layout — a single kW value, nothing else. (issue #188)

## [0.57.1] - 2026-07-06

### Fixed

- **The energy diagram's home node now shows both net and gross consumption when an EV is configured.** Previously, a 12.3 kW import with a 7.1 kW EV and a 5.2 kW house load drew the import spoke at the full 12.3 kW going to the home and the EV spoke leaving the home, with the home node showing 5.2 kW — which the eye read as 12.3 in, 7.1 out, 5.2 unaccounted. The home node's primary kW value is the busbar-sensed net (what the inverter actually reads), and a new sub-label now carries the gross (net + EV draw) so the user can reconcile the spokes against the total consumption. The home unit is "Net use" instead of "Consumption" to make the net-vs-gross distinction explicit. (issue #188)

## [0.57.0] - 2026-07-05

### Removed

- **The "Submit a Support Bundle" form is gone.** Bundles were useful in theory, but in practice the technical users who actually raise issues can copy logs themselves, and the rest never used the button. The Telegram support bot, the in-app bundle assembly, the GitHub-issues dropdown, and the build-time `SUPPORT_BOT_TOKEN` / `SUPPORT_CHAT_ID` secret wiring are all removed. If you need to share diagnostics, raise an issue on GitHub and attach the relevant pieces — the developer log ring is still reachable at `GET /api/logs` in developer mode.

## [0.56.0] - 2026-07-05

### Added

- **Glance at your system from an Apple Watch or any small screen.** A new `/mini` page renders just the live solar, battery, grid, and home numbers in a tiny layout that fits a phone or watch display, refreshing itself every few seconds. Open `http://<your-pc-ip>:7337/mini` in a browser, or copy the URL from Settings → Remote / Mobile Network Access. There's also a matching `/api/mini/status` JSON endpoint for building a custom iPhone Shortcut. Both are read-only and show only the glance fields (no serial numbers or settings).

### Fixed

- **Gateway startup is faster and the log line now tells you what's actually about to be polled.** The startup read on a Gateway with a persisted `GW…` serial no longer asks the dongle for register ranges that are unmapped on Gateway hardware, so detection completes sooner. The "Device model identified" line now lists the actual blocks the next model-aware poll will read, so it's obvious from the log when a freshly-detected Gateway is about to fetch the live telemetry bank instead of the lean single-phase set.

## [0.55.3] - 2026-07-05

### Fixed

- **Inverter temperature alerts no longer fire from one bad dongle reading.** Sudden impossible temperature jumps are now smoothed out before they reach the alert system, while genuinely sustained temperature changes still come through after a few readings. (issue #185)

- **The inverter details under the energy diagram are easier to read on phones.** The inverter model, temperature, and mode text now scales up on mobile so the status page remains legible on smaller screens.

## [0.55.2] - 2026-07-04

### Fixed

- **Export income is now counted reliably after the inverter's midnight reset.** The History Cost tab no longer gets stuck on £0 for export income when the first reading of the day still contains yesterday's total before the counter resets. Exported energy for the day is now priced normally once the reset arrives. (issue #184)

## [0.55.1] - 2026-07-03

### Fixed

- **The inverter temperature warning banner now refreshes as soon as you change its thresholds.** The red banner at the top of the app used to stick with the temperature limits that were loaded when the app started, so if you raised the high-temperature limit in Settings to clear a warning, the banner kept showing until you reloaded the page. Saving the new limit now clears or re-raises the banner right away. (issue #183)

- **Pausing the battery is now consistent across every entry point.** The pause command always enters "Eco Paused" — eco mode with discharge off and the reserve held at 100% — instead of occasionally taking a different action depending on how the pause was triggered.

## [0.55.0] - 2026-07-01

### Added

- **The EV charger node now shows whether a cable is plugged in.** Under the power value on the orbit diagram, the EV node reads "Cable In" or "No Cable" whenever the charger is reachable, so you can tell at a glance whether a car is physically connected even when it's not charging. It drops out of view when the charger can't be reached, so it never reports a cable state it can't actually see.

### Fixed

- **The EV charger status word no longer flips to "Disconnected" when the cable is unplugged.** Charger reachability and the physical cable are now tracked separately, so a reachable-but-idle charger with no cable shows "Connected" (with a "No Cable" line) instead of looking like the network has dropped.

## [0.54.0] - 2026-07-01

### Added

- **Three-phase inverters now show their built-in grid meter.** Three-phase and HV models expose the grid CT internally rather than over the external clamp bus, so it now appears on the Meters page as "Built-in Grid CT" instead of looking like a broken external meter reporting zeros.

### Fixed

- **House power no longer drops to zero on some firmware reads.** When the inverter returns no reading for house load (a real home always draws something), the app now falls back to the solar + battery − grid balance so the orbit diagram and tiles stay accurate.

- **Cosy charge slots keep their target SOC in the battery-safe range.** Saving a Cosy slot now bounds the target SOC between 4% and 100% before it reaches the inverter, so a malformed value can't ask the battery to over-discharge.

- **More reliable register writes and reconnections.** The Modbus client now rejects duplicate in-flight requests instead of silently dropping one, and double-checks the value echoed back in write acknowledgements (the dongle can send partial acks under load).

### Changed

- **The dongle serial is no longer auto-discovered.** It now comes only from the value saved in Settings. If your connection had been relying on auto-discovery and stops working, enter the serial manually on the Settings page.

## [0.53.0] - 2026-07-01

### Added

- **See your import cost broken down on the History Cost graph.** When you
  have a Standing Charge configured, the Cost tab's Import Cost line is now
  joined by two more lines: Energy Cost (what you pay for the units you
  actually import, at your time-of-use rate) and a dashed Standing Charge
  line (the fixed daily fee). The gap between Import Cost and Energy Cost is
  the standing charge, so you can see at a glance how much of your bill is
  the daily charge versus energy used. With no Standing Charge set the chart
  is unchanged. All three lines can be toggled from the legend and are
  included in the CSV export.

### Fixed

- **Grid-fed battery charging now uses the grid colour in the energy orbit.**
  When the battery is charging from the grid, the flow line and moving dot now
  stay red instead of using the battery-output green, so grid import for
  charging is visually distinct from battery discharge.

## [0.52.0] - 2026-07-01

### Fixed

- **Agile responds immediately when you change the current price decision.** Saving new "Charge when below" or "Discharge when above" values now re-checks the live 30-minute Agile slot straight away. If the current slot moves from discharge or charge into hold, the app clears the inverter's Agile slot without needing a restart.

- **Saving Agile thresholds no longer turns Agile back on.** The threshold Save button now only saves the threshold values; it no longer sends the old legacy "enabled" flag that could silently switch Standard back to Agile Full. Mode changes also preserve your saved thresholds instead of resetting missing fields to defaults.

- **Agile clears stale slots after a restart or region change.** If the app restarts after an Agile discharge window has ended, or you change Octopus region/location, the backend now re-checks prices and clears any stale inverter slot instead of leaving the old discharge running.

### Security

- **Tightened release-build workflow token scope.** The `verify-versions` gate in the release workflow now runs with read-only `GITHUB_TOKEN` permissions, matching the principle of least privilege that the other workflows already follow. Closes GitHub code-scanning alert #3.

## [0.51.1] - 2026-07-01

### Changed

- **Gateway polling is gentler on unstable dongles.** Gateway systems now read the live dashboard values every refresh but only fetch slower-changing detail and plant-configuration blocks periodically, reducing the sustained local Modbus load that could leave some Gateway dongles unresponsive overnight.

## [0.51.0] - 2026-06-30

### Added

- **Inverter temperature alerts.** As well as battery temperature, you can
  now set high and low thresholds for the inverter itself and get a
  notification — plus a banner at the top of the app — when it crosses
  them. The new thresholds sit alongside the existing battery temperature
  ones in Notifications, and are hidden for Gateway systems, which don't
  report inverter temperature.

- **Fault Status panel on the Inverter page.** Grid loss, inverter trips,
  and battery over-temperature now have their own section on the Inverter
  page so you can see at a glance whether anything is faulted, rather than
  only catching it via the alert banner (issue #174).

- **Inverter Trip notification toggle.** A separate option in
  Notifications lets you opt into a push alert when the inverter reports a
  fault, independently of the grid-loss alert.

### Changed

- **Each fault now gets its own banner.** When several things are wrong at
  once — a grid outage and an inverter trip, say — the app shows a banner
  for each instead of collapsing them into a single message that only
  mentioned the first one.

## [0.50.2] - 2026-06-30

### Fixed

- **Daily energy figures no longer falsely reset to zero after sunset.**
  The PV2 daily-energy register reads as zero once the sun goes down, and
  the app was treating that drop as a legitimate midnight reset — so
  today's solar generation (and the derived totals) would collapse to zero
  in the evening and corrupt the history graph. Resets are now only
  accepted within a ±65-minute window around midnight, and after-dark PV2
  readings are checked against the aggregate solar register before being
  trusted.

## [0.50.1] - 2026-06-29

### Fixed

- **Windows CI no longer fails on bash retry loops.**
  The GitHub Actions Windows runner defaults to PowerShell, which rejects
  `for attempt in 1 2 3; do ... done` syntax. The build step now explicitly
  sets `shell: bash` so the retry logic works on all platforms.

- **E2E test settings no longer cause the backend to discard the config.**
  The `last_backfill_completed` field was serialised as an empty string
  (`""`) instead of `null`, which made Rust's `Option<NaiveDate>`
  deserializer reject the entire settings file. The backend fell back to
  defaults (no host, no serial), causing every Modbus-write-verification
  test to fail. Both the `.ts` source and the compiled `.mjs` copy now
  emit `null`.

- **Orbit diagram status words now respect the grid direction.**
  The `statusFor()` function in `EnergyOrbitDiagram` fell through to
  `'Idle'` for the grid node when no flow had a matching direction,
  even when `grid_power` was non-zero. The grid, solar, and battery
  nodes now carry a pre-derived `status` field from `buildEnergyFlows`
  so the diagram always shows the correct label.

- **Orbit diagram ball-speed test pinned to current geometry.**
  The `BASE_SPEED_PX_PER_S` was halved from 90 to 45 in a prior release,
  but the test assertion still expected the old longer spoke duration.
  The threshold was lowered to match the actual ~87 px spoke at 45 px/s.

## [0.50.0] - 2026-06-29

### Fixed

- **Directional power charts no longer collapse to ~0 at coarse zoom.**
  When the History page bucketed charge and discharge into the same wide
  time window, the two directions cancelled each other out and the chart
  looked flat. The server now averages each direction's magnitude
  independently per bucket, so a battery that charges at 2 kW and
  discharges at 3 kW across a 6-hour window shows both as separate
  positive lines instead of a single ~1 kW net. The same fix applies to
  the Grid Power chart (import vs export). Thanks to
  [@bendavies](https://github.com/bendavies) for the rework (PR #166).

- **The daily energy chart now resets at the right time during BST.**
  The inverter's `today_*_kwh` counters reset at local midnight, which
  in summer is 23:00 UTC. The old code only allowed a reset across a
  UTC-day boundary, so the chart deferred the visible drop to 01:00
  instead of 00:00. The reset is now detected from the data itself — a
  collapse to near zero confirmed by the next sample — so it works
  correctly for local-clock and UTC-clock inverters in any timezone.
  Thanks to [@bendavies](https://github.com/bendavies) for the fix
  (PR #171).

- **Force Discharge with a duration now survives an app restart.**
  If you set a 20-minute Force Discharge and the app restarted before
  the window expired, the inverter stayed in the force state
  indefinitely — the end-time was only tracked in memory. The poll
  loop now persists the slot end-time and auto-reverts to the pre-force
  state after a restart, matching the existing in-session behaviour.

- **The energy flow diagram no longer draws a false home spoke when
  the house is idle.** During a battery discharge with the house at or
  below the noise floor, the diagram used to route the full discharge
  through the home node — making it look like the house was consuming
  power it wasn't. The discharge now routes straight to the grid in
  that case, matching the home hub's idle rule. (Issue #172)

- **The inverter mini-card pill no longer clips long battery-mode
  labels.** On AC-coupled inverters the pill below the radial diagram
  was too narrow for labels like "Timed Demand (Discharging)", which
  spilled past the border. The pill is now wider and the text is
  better centred vertically.

- **Mobile layout no longer overflows on the Logs page and Charging
  Mode selector.** The filter input, Refresh button, capture level
  selector, and Charging Mode dropdown now stack vertically on narrow
  viewports instead of running off the right edge of the screen.

## [0.49.1] - 2026-06-29

### Fixed

- **The release pipeline no longer fails on the Windows matrix runner.** The Install Tauri CLI step was using a bash `for` retry loop while `windows-latest` defaults GitHub Actions to PowerShell, so every Windows release build hit `Missing opening '(' after keyword 'for'.` before it could even compile. The step now pins `shell: bash`, which matches the rest of the matrix and brings Android in line for consistency. No user-visible behaviour change — this release exists so the next one actually publishes its Windows and Android assets.

### Changed

- **`EnergyOrbitDiagram` has more tests.** Battery SOC text now uses a fixed contrast colour rather than the SOC tier colour, so dark-on-dark and light-on-light pairs are enforced by the suite. Solar-only spokes turn yellow when solar covers the whole charge, battery-origin spokes keep a consistent colour regardless of SOC, and discharge / discharge-to-grid flows always use the battery output accent. Pure test work — no shipped surface changes.

## [0.49.0] - 2026-06-29

### Removed

- **Minimal Telemetry Mode toggle removed.** The Developer-mode option that skipped optional model-specific poll blocks (extended schedule slots, AC config, three-phase config, gateway input banks) to reduce per-cycle timeout exposure on unstable dongles was added in 0.47.0 and, in practice, was almost never the right answer — the limit-slider regression it was meant to head off (AC-coupled / three-phase charge and discharge limits sit in optional blocks at HR 313/314 and HR 1108/1110) proved easier to fix by always polling those specific registers than by gating the whole block set behind a flag nobody could predict the consequences of turning on. Removing the toggle means one less hidden switch in Settings, one less thing for a tester to remember to set, and one less branch the poll loop has to carry for the indefinite future.

- **"Full-power discharge in Eco mode" setting removed.** This was a cloud-only `full-power-discharge-in-eco-mode` GivEnergy feature with no local Modbus register — HEM stored an explicit user override so a Timed Export slot would force full power output while Eco / self-consumption (HR 27 = 1) stayed on. In practice the override was a footgun: it would silently change how every Eco-window discharge behaved, and the underlying behaviour it tried to reproduce is not actually reliably available without the cloud-side handshake. Settings that have the field written will simply ignore it on next load.

### Added

- **A shared `<AwaitingConnection/>` placeholder component replaces the copy-pasted spinner blocks that used to live inline on the Status, Battery, Solar, Inverter, Meters and Control pages.** They had drifted apart in both wording and gating — the Status page used one set of strings, the Control page used another, and Battery / Solar / Inverter / Meters each had their own "Connect to an inverter" card with subtly different copy. Centralising them keeps the alignment permanent; the message line (Waiting for data / Connection lost — reconnecting / Disconnected — will retry automatically), the host line and the Retry button all come from one source. The Control page now also gates on `!snapshot || connectionState !== 'connected'` (matching the other tabs) instead of just `connectionState !== 'connected'`, so the very first cycle after TCP comes up — when the backend has nothing yet to show — looks the same as a reconnect.

- **End-to-end tests now use a single shared, isolated settings helper.** Every Playwright spec previously wrote its own hand-rolled `settings.json` under `os.tmpdir()`, with subtly different schemas (some missing `disable_auto_discovery`, some omitting the `alerts_config` / `weather_config` blocks, the gateway script relying on `HOME` alone with no `GIVENERGY_LOCAL_CONFIG_DIR` fallback). The new `e2e/test-settings.ts` (with a `.mjs` mirror for Node-only scripts) writes a complete test-appropriate config under a unique per-call temp dir, sets both `HOME` and `GIVENERGY_LOCAL_CONFIG_DIR` on the spawned backend, disables LAN discovery, and disables alerts + weather so a test run never contacts Telegram, ntfy, Pushover or Open-Meteo. The Rust `with_isolated_config_dir` helper was rebuilt around an RAII `IsolationGuard` so the env-var reset and temp-dir cleanup are panic-safe; a new pair of tests pin the isolation contract (sync and async panic paths, plus "never touches a staged production config").

### Fixed

- **Modbus writes now reach AC-coupled and Gen1 inverters.** The poll loop correctly switches the read slave to `0x31` for those models, but every write was hard-coded to `0x11`. The dongle echoed the frame back so the call looked successful, but the inverter at `0x31` never received the write — charge targets, discharge slots, mode changes and limits silently had no effect on AC-coupled and Gen1 installs. Writes now go to the same slave the inverter is actually listening on.

- **The desktop app now binds only the configured port.** Launching a second Home Energy Manager used to fall forward to 7338, 7339, etc. (up to 20 ports), leaving two processes running and risking the window attaching to the older instance's UI; both headless and dev builds already bound a single port. The production build now matches them, and shows a clear "another instance is likely already running" error if the bind fails.

### Changed

- **The Settings page labels and tooltips now consistently use the capitalised form "Standing Charge"** (matching the same wording in the daily consumption report and Telegram / ntfy / Pushover messages). No functional change.

## [0.48.1] - 2026-06-28

### Changed

- **The Android APK that v0.48.0 advertised in its download table is now actually published.** 0.48.0 is otherwise unchanged — this release exists to ship the missing Chromebook / Android build after the v0.48.0 release pipeline failed to upload the APK twice in a row on transient GitHub-Actions infrastructure blips. The release workflow now retries the Android CLI install and build steps so the next infrastructure hiccup doesn't lose an asset again.

## [0.48.0] - 2026-06-28

### Added

- **Agile Octopus mode now drives the inverter through its native charge and discharge slot schedule instead of the momentary force-charge / force-discharge registers.** The inverter itself becomes the source of truth for whether a slot is firing, which removes a whole class of crash-recovery and cosy-conflict bugs and lets the four-row mode summary on the Inverter page correctly show "Timed Charge — active · charging now" during a cheap window (previously it only ever showed "armed" because no slot was actually written).

- **Two new Agile sub-modes — "Agile — Charge only" and "Agile — Discharge only" — let price-driven decisions run alongside your manual schedule.** Charge Only drives the cheap-window charge slot from Octopus prices while your Discharge Schedule and Timed Discharge keep full control of the discharge side; Discharge Only is symmetric. The dropdown groups the three Agile options under an optgroup so they're easy to find.

- **Schedule sections that coexist with an Agile sub-mode are now greyed out with an explicit "Controlled by manual timer — not changed by Agile" label.** Previously a slot rendered dim could mean either "configured but not armed" or "Agile has taken over", and there was no way to tell which. The label makes the reason self-explanatory.

- **The Agile threshold sliders hide themselves when their direction isn't owned by the active sub-mode**, with a small hint showing the hidden value so you know your setting is preserved. A 5p minimum gap between the charge and discharge thresholds is now enforced on save to keep the pair from being inverted or overlapping.

### Changed

- **The Octopus Agile pricing endpoint is now configurable** via a new `api_base_url` field on `/api/agile`, defaulting to the real Octopus URL. Self-hosters can point at a mirror; the test suite points at a local mock server.

### Fixed

- **The "Discharge when above" help text no longer claims the battery only powers the home.** Agile discharges to the grid at full power during expensive windows (export mode), which is the whole point of running it against Octopus prices; the help text now says so.

- **Control page no longer shows editable controls while the inverter connection is lost.** It used to keep rendering the Quick Actions, mode toggles, charge / discharge schedule editors and limit sliders against a stale snapshot during a reconnect cycle, with Save buttons that POSTed to a backend that couldn't reach the dongle — visibly interactive, silently broken. The page now mirrors the Status page's pattern: when the poll loop reports `reconnecting` or `disconnected`, the controls are replaced with a "Connection lost — reconnecting…" screen (with a Retry button) and reappear automatically once the next Connection `{ state: Connected }` frame arrives.

- **The poll loop no longer tears down a TCP-healthy session just because the first read after connect times out.** The old warmup read was a kill-switch: any failure set `session_unusable`, which forced an immediate disconnect / reconnect and incremented the dead-session back-off. When the dongle's TCP stack is fine but its Modbus processor is briefly slow (the exact pattern in the report: three timeouts, immediate TCP reconnect, fresh TCP, warmup fail after 27 s, repeat), this produced an unbroken chain of 5–30 s reconnect cycles with no useful polls in between. The warmup now logs and continues — TCP up means keep going, matching GivTCP's `watch_plant()` model — and a genuinely unresponsive session is still caught by the inner poll loop's 3-cycle timeout budget (~36 s). Warmup retries are now aligned with the steady-state poll's per-block retry budget, so a slow-but-healthy dongle is allowed to recover instead of being condemned after one multi-block read fails.

## [0.47.0] - 2026-06-28

### Added

- **Timed Discharge is now available on Gen3 Hybrid inverters running ARM firmware 312 or newer.** The pause-discharge registers (HR 318-320) behind the Timed Discharge feature were unreachable on Gen3 Hybrid because the full HR 300-359 AC-config block times out on that family; the app now reads them with a targeted 3-register probe instead. The toggle and schedule section appear only when the inverter reports ARM firmware 312 or above, matching the reporter's observed behaviour.

- **The Inverter page battery summary now shows the four independent mechanisms side by side.** Instead of a single derived label like "Timed Demand", the Battery section lists Eco, Timed Charge, Timed Export and Timed Discharge with off / armed / active states, using the same battery-accent dots as the Control page buttons. This fixes the mislabel where an inverter running Eco plus full-power Timed Export showed as "Timed Demand".

### Fixed

- **Zero-length schedule slots (00:00–00:00) no longer read as an always-active window.** They are now treated as disabled, which keeps the new "armed · ... now" suffixes from lighting up when a slot is effectively empty.

## [0.46.2] - 2026-06-28

### Fixed

- **Timed Discharge is now hidden on inverters that can't use it.** The pause-discharge window behind Timed Discharge only exists on AC-coupled, AC three-phase and All-in-One models; on every DC hybrid (Gen 1/2/3/4 included), three-phase, Gateway and EMS inverter the toggle and its schedule were shown but silently did nothing, because those controls don't exist there and the inverter never reported the state back. Those models now hide the Timed Discharge toggle and its schedule section, and the backend rejects the request instead of silently dropping it.

- **Gen 3 Hybrid no longer wastes a poll cycle on an AC-output block it doesn't have.** It was being asked every cycle for the AC-config registers that only AC-coupled and All-in-One models expose, needlessly risking a timeout on each poll.

## [0.46.1] - 2026-06-28

### Fixed

- **Gen 1 Hybrid "Battery Charged" and "Battery Discharged" home-page tiles no longer flat-line at 0.0 kWh on firmwares that populate alt1 but not alt2.** The decoder's alt2 (IR(182)/IR(183)) override for Gen1 Hybrid was unconditional, so on firmwares — like ARM 451 — that leave those alt2 registers at 0 while alt1 (IR(36)/IR(37)) carries the real daily totals, the override wiped out the working alt1 values and the home page tiles read 0.0 kWh even while the inverter was clearly charging and discharging. The override now only fires when at least one alt2 register is non-zero, so the alt1 totals remain visible on those firmwares. (#164)

## [0.46.0] - 2026-06-28

### Added

- **Timed Discharge and Discharge Schedule are now editable in Cosy mode.** Selecting Cosy in the Charging Mode dropdown used to hide the Timed Discharge pause window and the Discharge Schedule (the slot editor that drives Timed Export), forcing users back to Standard just to configure them. Since Cosy now only owns the force-charge side and pause-discharge / Timed Export are independent inverter mechanisms, both sections stay visible in Cosy — you can layer them, e.g. Cosy force-charges 02:00–05:00 while Timed Discharge blocks discharge outside 16:00–19:00. Agile still hides both, since price-based logic owns both directions there.

## [0.45.0] - 2026-06-28

### Changed

- **Energy Tariffs now support up to 10 windows per tariff (was 6).** Both the Import and Export tariff editors on the Settings page can now hold up to 10 time-of-use windows — matching the inverter's own 10-slot schedule ceiling so Octopus Flux-style tariffs with multiple rate bands can be mirrored 1:1 without compressing windows. The "Add window" button hides itself at the new cap; existing tariff configs in `settings.json` keep their slot count unchanged.

## [0.44.0] - 2026-06-28

### Added

- **Standing Charge (p/day) on the Energy Tariffs editor.** UK-style tariffs charge a flat daily fee on top of the per-kWh rate; the Settings page now exposes a single "Standing Charge (p/day)" input directly below the Export tariff card. The value rolls into the History page's cumulative Import Cost graph as a visible per-day step (the line steps up by one day's worth at every local midnight the window covers), into the daily Consumption Report's Net cost line with a labelled footnote showing where the fixed cost came from, and into the Power page's Consumption Report as four new cost tiles (Import Cost, Export Income, Net Cost, Standing Charge) honouring the currently-selected range and offset. Leave blank for no Standing Charge. (#131)

### Changed

- **Control page battery presets now match GivEnergy Cloud’s independent mechanisms.** Eco, Timed Charge, Timed Export and Timed Discharge are shown as separate controls that can coexist instead of one mutually-exclusive mode picker. Timed Discharge now uses the inverter’s pause-discharge window internally, and Settings → Developer includes a compatibility toggle for inverters that can run full-power Timed Export while Eco stays enabled.

- **Battery and grid power values no longer carry a `−` / `+` sign prefix on the Status, Battery, or Inverter pages.** The orbit nodes and BatteryPanel used to show things like `-839W + Discharging` and `-198W + Exporting`, which read as a sign-convention bug for non-technical users. Now they show the plain magnitude (`839W`, `198W`) and rely on the existing status badge and the Generating / Importing / Charging / Discharging / Exporting / Idle status word under each orbit node to convey direction.

- **"Show Node Status Words" now defaults to on.** The status words are now the primary direction signal, so they're visible by default on the Status page. The toggle in Settings → Panel Controls is still there for anyone who prefers the bare value.

## [0.43.1] - 2026-06-27

### Fixed

- **Timed Export is now its own battery mode instead of being folded into "Timed Discharge".** The app used to show a single "Discharge" schedule and labelled an inverter that was actually exporting to the grid as "Timed Discharge", disagreeing with GivEnergy Cloud. "Timed Discharge" (battery covers the home) and "Timed Export" (battery sends surplus to the grid) are now separate, selectable modes. (#156)

## [0.43.0] - 2026-06-27

### Fixed

- **History charts and daily-total tiles now self-heal corrupted counter values.** The dongle occasionally dips or zeroes the "today" solar / battery / grid energy counters when it isn't a genuine midnight reset, which left visible notches and gaps in the history charts. Those spurious dips are now detected and repaired on the fly, and a stuck solar total is rebuilt from the live power readings, so the charts and the day-total tiles read smoothly again.

- **PV2 no longer shows phantom power when only one string is wired.** On single-string installs the second MPPT register can return stray non-zero values, which showed up as spurious PV2 wattage on the Solar tab and in history. The decoder now zeroes PV2 power when there's no real voltage or current on that string.

### Changed

- **The plain-English overview sentence under the energy flow diagram has been removed**, along with its Settings toggle. The radial diagram and the tiles already convey the same information, so the extra caption was redundant.

## [0.42.0] - 2026-06-27

### Added

- **Bottom nav now uses the same colour language as the energy flow diagram.** Status, Power, Battery, Solar, Inverter and Meters each take on their matching diagram accent when active, so the bottom bar and the radial diagram read as one visual system instead of two. The Battery tab follows the live battery colour — green when it's healthy, amber mid-range, red when low — so the tab itself tells you at a glance whether to worry about state of charge. History, Control and Settings stay on the original cyan because they don't map to a node.

- **Active energy flow lines are colour-coded by source.** The spokes and outer-orbit arcs now light up in the colour of whatever is flowing through them — solar yellow for generation, red for grid import, amber/green/red for battery depending on state of charge, purple for the EV charger — with the moving dot riding on top in the same colour, so direction and strength are readable at a glance. The grey idle rails underneath are unchanged.

### Fixed

- **The Status dashboard handles Gateway devices without crashing.** Gateways don't expose per-pack battery current / voltage / temperature, inverter temperature or PV voltage, and the backend reports those fields as null. The radial diagram, the Inverter page battery row and the cold-battery warning now all render an em-dash instead of `0.0A` / `0°C`, and the diagram no longer chokes on the missing telemetry at launch.

- **The battery symbol and battery-origin flows follow the live battery colour.** The battery node background, glyph body, state-of-charge ring and the moving ball / track that represents battery charge or discharge all share the current state-of-charge tier colour (green / amber / red) instead of a fixed yellow, matching the colour the battery tab already shows at the bottom of the screen.

- **Discharging past the house load draws a battery → grid dot.** When the battery is discharging more than the house can absorb (timed export, forced discharge), the excess now shows up as a separate dot running from the battery straight to the grid on the outer orbit, matching how the GivEnergy app draws the same situation. The discharge dot into the home is still drawn first; the battery → grid one only appears when there's actually excess to export.

- **PV strings show a V/A sub-label under the solar power value.** When the inverter reports a real PV voltage, the radial diagram shows `350.4V/6.5A` as a small grey line under the kW value, the same way the old inverter-centred diagram used to. Strings without voltage telemetry (Gateways) fall back to current-only.

- **The Inverter page shows the real Target SOC on three-phase and HV inverters instead of always reading 4%.** On those devices the firmware writes the "Target SOC" to the per-slot register (HR 242 for charge slot 1) rather than the global HR 1111, and the app was clamping the uninitialised HR 1111 to its 4% floor — so the Inverter page always showed `4%` no matter what you'd set on the inverter. The decoder now reads HR 242 back as the authoritative value for three-phase-class devices when HR 1111 is uninitialised, and the per-slot target survives the round-trip through the slot-time decode. Single-phase and AIO behaviour is unchanged.

## [0.41.0] - 2026-06-26

### Fixed

- **The manual Inverter Address field now validates like the EV Charger field.** Typing a malformed address (a missing octet, out-of-range numbers, letters) now turns the field red, shows a hint, and disables Connect instead of letting a bad host be saved and retried forever — the same IPv4 check the EV Charger field already had. See #153.

- **The Grid Voltage chart uses a tighter y-axis so fluctuations are readable.** Grid voltage sits in a narrow band (~230–240 V), so the old 0-based axis squashed the line flat against the top and hid the day-to-day variation. The axis now snaps to the recorded range ±10 V, giving the line room to breathe while keeping the absolute scale honest. See #152.

## [0.40.15] - 2026-06-26

### Added

- **The Status dashboard now has a cleaner radial energy view.** The live flow diagram is closer to the reference-style home energy dashboard, with orbiting solar, grid, battery and EV nodes, faster movement for larger flows, clearer mobile layout, lighter symbol backgrounds in light mode, and optional overview/status wording in Panel Controls.

### Fixed

- **Battery mode labels now keep the real inverter mode visible during timed windows.** A running charge or discharge window now shows labels such as `Eco (Charging)` or `Timed Export (Discharging)` instead of the vague `Override`, so Eco mode is no longer made to look like a different underlying mode. See #151.

## [0.40.14] - 2026-06-26

### Fixed

- **The Charge Schedule no longer shows a leftover slot as if it were armed.** Some inverters keep a factory or previously-set time window in the charge slot registers (e.g. 02:00–05:00) even after you turn scheduled charging off, and because those registers are non-zero the app used to paint the slot as an active charge — toggle on, times filled in, a Target SOC — even though the battery never charged and the GivEnergy cloud showed nothing there. A scheduled charge needs both the slot times *and* the master charge-enable flag to actually fire, and the app was only looking at the times. Charge slots that are configured but not enabled now appear dimmed with a clear "Not active — enable charging to arm this slot" notice, so the schedule reflects what the inverter will actually do. The slot configuration itself stays visible (it never gets hidden just because charging is off, which was a past bug of its own), only its armed state changes. See #135.

## [0.40.13] - 2026-06-26

### Fixed

- **Switching to Eco no longer erases your discharge schedule.** On Gen3 inverters the app has to clear the discharge slot registers for Eco to stick — the firmware otherwise keeps re-arming discharge the moment any slot register is non-zero — but doing so used to wipe your configured schedule and then lock the Timed toggle out, because there was no longer a slot to switch back to. You had to re-enter the whole schedule by hand every time you popped into Eco. The app now backs your schedule up the moment you switch to Eco (or Pause, or Export Paused), still shows the saved slots in the Eco-mode slot editor so you can see they haven't gone anywhere, and restores them automatically when you switch back to Timed. The backup survives an app restart too, so a crash mid-Eco no longer loses your schedule. See #137.

- **AC Charge Power Limit / AC Discharge Power Limit sliders now read back correctly when Minimal Telemetry Mode is on.** On AC-coupled inverters those limits live in HR 313/314, which sit inside the optional AC config block (HR 300-359) — the very block Minimal Telemetry Mode was skipping to cut per-cycle timeouts. The dongle was happily accepting the writes, and the GivEnergy app would show the new value, but HEM's own slider read 0% on the next refresh because the read-back never happened. The same problem applied to three-phase / HV / AIO hybrid inverters, where the active limits live in HR 1108/1110 inside the optional three-phase config block (HR 1080-1124). Minimal Telemetry Mode now still skips extended slots, three-phase telemetry, and the gateway input banks — the trade-off it was originally designed for — but keeps polling the one block per device type that actually holds the limit register, so the slider reflects what the user just set without re-introducing the timeout exposure the mode was built to avoid.

## [0.40.12] - 2026-06-25

### Fixed

- **Quick actions now actually work on the GivEnergy Gateway.** Force Charge, Force Discharge, and the charge/discharge schedule were being written to the three-phase control registers (HR 1080–1124), which a Gateway has no registers for, so the command returned success but the inverter never did anything. The Gateway is a single-phase-class controller for scheduling — it forwards the standard charge/discharge slot and SOC writes to its child AIO(s) — so the app now routes those commands to the registers a real Gateway honours (HR 94/95, 56/57, 96, 116), matching what GivTCP and the givenergy-modbus reference library do. See #149.

## [0.40.11] - 2026-06-25

### Fixed

- **The app recovers from a flaky inverter dongle in seconds instead of minutes.** When the dongle briefly stops answering after a network blip — still on the network, just not replying for a moment — the app now reconnects within a few seconds and gives a freshly-connected dongle more time to come good before giving up, mirroring how GivTCP handles the same situation. Previously a single missed check after a reconnect could condemn an otherwise healthy socket, and the reconnect delay then climbed in stages all the way to ten minutes, leaving the dashboard dark long after the dongle had recovered on its own.

## [0.40.10] - 2026-06-25

### Added

- **`givenergy-local-safe` wrapper for Raspberry Pi rendering issues.** A small wrapper at `scripts/run-with-software-renderer.sh` exports the two WebKitGTK env vars that force the legacy software renderer, then launches the app — fixes the blank window, banding, and "installs but doesn't open" symptoms reported on Raspberry Pi 4 and Pi 5. Install with `sudo install -m 0755 <(curl -fsSL https://raw.githubusercontent.com/psylsph/home-energy-manager/master/scripts/run-with-software-renderer.sh) /usr/local/bin/givenergy-local-safe` and launch through `givenergy-local-safe` instead of `givenergy-local`. See #150.

- **Unconfigured-UTC container warning on headless startup.** The headless server now prints a prominent WARN at startup if it detects the resolved local offset is UTC+0 with no `TZ` set, so Docker/unRAID/NAS containers that forgot to mount `/etc/localtime` no longer silently produce wrong day boundaries for the daily report, cost time-of-use slotting, and the cumulative-counter midnight rollover. An explicit `TZ=UTC` is respected as intentional and does not warn. See #134.

### Fixed

- **History Cost totals now agree across every date range, and price your energy at the right tariff.** The Import Cost and Export Income figures on the History → Cost tab were rebuilt in the browser from data the server had already averaged down, so the £ totals drifted depending on which range you'd picked, and on wider ranges a whole day's energy could end up priced at a single off-peak rate — quietly dropping the evening peak. The running total is now built on the back end from the full-resolution readings, charging each increment of energy at the peak or off-peak rate for the moment it actually happened, so every range — this week, this month, this year — comes out the same, and the figures are correct for time-of-use tariffs. This completes the fix started in 0.40.2 and 0.40.3. See #133.

- **History "Today" and "Month" now use your local midnight, not the server's.** The chart x-axis was already browser-local, but the data query was still bounded server-side, so a UK user on a UTC container saw the chart say "Today 00:00–23:59" while the data was actually 01:00–01:00 BST. The frontend now sends an explicit `start_ms`/`end_ms` window computed from your local midnight, and the server honours it. See #134.

Thanks to [@bendavies](https://github.com/bendavies) for the History Cost rework in this release (PR #148).

## [0.40.9] - 2026-06-25

### Added

- **Minimal Telemetry Mode for chronically unstable dongles.** A new *Minimal Telemetry Mode* toggle in *Settings → Developer* lets the app skip the optional model-specific register blocks (extended schedule slots, AC charge/discharge limits, three-phase config, gateway aggregation) and read only the standard power/SOC/battery blocks each cycle. SOC, solar, grid, and home readings stay identical; the savings show up on a flaky dongle as fewer timeouts and shorter reconnect storms, since the poll loop now spends less time waiting on the optional pages. The change takes effect on the next poll cycle — no reconnect needed — and the toggle is off by default.

## [0.40.8] - 2026-06-25

### Fixed

- **Inter-request delay matched to GivTCP's 500ms.** The Modbus client was spacing register-block reads 150ms (single-phase) / 250ms (three-phase) apart, but the GivEnergy dongle — especially after a firmware update — needs more breathing room than that or it drops frames. Both single-phase and three-phase now use the same 500ms inter-request delay that GivTCP ships with, which is the known-good value across the full device range.

## [0.40.7] - 2026-06-25

### Added

- **Subtle chart grid lines for less visual noise.** A new *Chart Grid Lines* setting in *Preferences → Panel Controls* lets you drop the Power, History, Battery, and Solar charts from the 2-px dashed grid to a hairline that sits behind the data series. The default weight is unchanged so most users see no difference; pick *Subtle* if the grid lines were competing with the series for your eye. See #111.

## [0.40.6] - 2026-06-25

### Added

- **Solar Today is now split into per-string PV1 and PV2 totals.** The Solar page PV1 and PV2 cards each show their own Today row, the Inverter page Solar Inputs section lists PV1 Today, PV2 Today and the combined Solar Today, and the History → Solar tab adds a 3-line energy chart (PV1, PV2, Total) so you can see at a glance whether one string is underperforming. Per-string registers are sanitised against the same 200 kWh ceiling and rate-check the aggregate uses, so a corrupted single-string value can't poison the total. See #108.

## [0.40.5] - 2026-06-25

### Fixed

- **EV Charger now reads "Idle" when it reports state=1.** After a charging session ends and the cable is unplugged, the GivEnergy charger reports `state=1` (Idle) over Modbus but the Status page was still showing "Disconnected" — accurate for the cable, but not what the charger's own display says. The diagram node now reads "Idle" in that case, matching the EVC. Every other label (Charging / Connected / Disconnected / Not Found) is unchanged. See #139.

## [0.40.4] - 2026-06-25

### Fixed

- **EV Charger label now tells you whether it was ever reachable.** When the
  EVC icon on the Status page shows "Disconnected", it's been telling you a
  lie if the charger host has actually never answered. The label now reads
  "Not Found" in that case, so a typo in the Charger Address field (the
  classic being `10.1.71` instead of `10.1.1.71`) is obvious instead of
  looking like a network outage. Once a charger has responded at least once,
  it switches to the honest "Disconnected" / "Connected" / "Charging" labels
  and stays there. The Settings page now also refuses to save a malformed
  address and flags the field red as you type, so the typo never reaches
  the backend in the first place. See #138.

## [0.40.3] - 2026-06-24

### Fixed

- **6-month and 1-year Cost totals no longer collapse.** On the History → Cost tab, the 6-month and 1-year Import Cost and Export Income figures were a fraction of the 30-day total even though they covered more time, because the midnight rollover of the daily counter was no longer recognised once the buckets got wider than a few hours. The cost accumulator now treats a bucket that crosses local midnight as the start of a new day, so every day's energy is counted in full regardless of the selected range. Follow-up to the 0.40.2 spike-clamp fix, which stopped discarding large legitimate per-bucket energy but did not address the rollover itself. See #133.

- **The £ symbol on the Cost chart is no longer cut off.** The narrow left margin that other History charts use was pushing the leading `£` past the edge of the chart at narrow viewports; the £ axis now has its own room to render.

## [0.40.2] - 2026-06-24

### Fixed

- **History Cost totals no longer shrink as you widen the range.** On the History → Cost tab, the cumulative Import Cost and Export Income figures were being thrown away whenever a single time bucket held more than a fixed amount of energy — and that fixed amount got easier to exceed the wider the range, because a 12-hour bucket naturally holds far more energy than a 30-minute one. The threshold now scales with the bucket size, so the same data adds up to the same £ total whether you're looking at the last week, the last month, or the last six months. See #133.

## [0.40.1] - 2026-06-24

### Fixed

- **Test suite no longer fails lint.** A leftover unused type import in the cost chart unit tests was tripping the CI lint check; removing it gets the v0.40.0 release green again.

- **Release builds no longer fail on transient crates.io network blips.** The build workflow now caches Rust dependencies and build artifacts via `Swatinem/rust-cache`, so a single dropped TLS handshake (like the OpenSSL `unexpected eof` that killed the v0.40.0 `tauri-macros` download) won't bring down the whole release — subsequent runs hit the cache instead of re-downloading the registry, and partial builds are preserved on failure so a retry picks up where the last run left off.

## [0.40.0] - 2026-06-24

### Added

- **Combined cost chart on the History page.** Import Cost and Export Income
  now share a single chart with per-series toggle, so you can see both
  cumulative £ figures on the same graph at a glance. The two separate
  charts are replaced by one overlay.

- **Combined temperature chart on the History page.** Battery, inverter,
  and ambient temperatures now share a single chart with per-series toggle,
  making it easy to compare all three on the same scale. The three separate
  charts are replaced by one overlay; the two differential charts
  (Battery − Inverter, Battery − Ambient) remain as separate charts.

- **Unit tests for cost accumulation logic.** The cumulative import/export
  cost computation was extracted from inline HistoryPage code into a
  testable module with 26 tests covering monotonic accumulation, midnight
  rollover, spike clamping, missing-data gaps, and combined cost with
  different import/export tariff rates.

## [0.39.2] - 2026-06-24

### Fixed

- **Tariff rates now keep two decimal places.** The Rate field under Settings → Energy Tariffs was snapping to one decimal place (0.1 p/kWh), so real-world prices like 25.47 p/kWh got rounded to 25.5. You can now enter and save rates exactly as published, and the History page cost figures use that full precision rather than the rounded value. Closes #130.

## [0.39.1] - 2026-06-24

### Fixed

- **Faster reconnect when the dongle's Modbus processor wedges.** If the
  dongle stops answering any register read but its TCP socket stays open —
  a state the OS takes 5–10 minutes to notice with an RST — the poll loop
  now disconnects and reconnects after roughly 36 seconds of sustained
  timeouts instead of hammering the same dead session until the kernel
  gives up. Most users will see this as a brief "Reconnecting…" flash on
  the dashboard instead of an extended period of stale readings. Follow-up
  to the per-block retry change in 0.39.0, which correctly stopped tearing
  down the socket on *occasional* timeouts but inadvertently stopped
  reacting to *sustained* ones.

## [0.39.0] - 2026-06-24

### Added

- **Per-block retry on Modbus timeout.** Instead of counting timeouts toward a
  3-strikes disconnect, the client now retries individual register blocks that
  time out (up to 3 attempts with 500ms delay). Only hard TCP errors
  (connection lost, send/receive failure) trigger a reconnect. This matches
  the GivEnergy dongle's behaviour: it sometimes pauses between responses but
  recovers if re-prompted, and tearing down the TCP connection on a timeout
  was unnecessarily costly (warmup + model re-detection + grace period).

- **Dongle misbehaviour E2E tests.** New Playwright tests exercise the
  simulator's `--dongle-misbehaviour` modes (DropConnection, Intermittent,
  EmptyData, StaleData) against the per-block retry and sanitization layers.
  Each test manages its own simulator + backend instance.

### Changed

- **Warmup read after connect** now uses `read_blocks_resilient` so a single
  slow block during warmup is retried before declaring the session unusable.
- **Error handling in poll loop** no longer tracks `consecutive_failures` or
  disconnects after 3 timeouts. Timeouts are logged as transient warnings and
  the next poll cycle continues normally.

## [0.38.3] - 2026-06-24

### Fixed

- **All-in-One charge slot toggle no longer reverts to ON after navigating away.**
  Turning a charge slot off and leaving the Settings page would show the toggle
  back on when you returned, even though the inverter had correctly disabled it.
  The slot time registers were not being cleared on disable, so the next poll
  still saw the old times and reported the slot as configured. Closes
  [#106](https://github.com/psylsph/home-energy-manager/issues/106).

### Added

- **Comprehensive All-in-One test coverage.** 30 new Rust tests covering AIO
  register routing for charge/discharge limits, EPS, extended charge slots 2–10,
  discharge slots, validation boundaries, and the slot-toggle round-trip fix.
  Plus 6 new Playwright E2E tests that configure the mock server as an AIO and
  verify the full API and UI path.

## [0.38.2] - 2026-06-23

### Fixed

- **Force Discharge with a duration now returns to Eco when the slot ends.** Previously, hitting Force Discharge with a 20-minute Quick Action Duration would leave the inverter in a "paused" state (export mode, discharge enabled, but no active slot — no charge from solar, no discharge) after the slot expired, requiring a manual switch back to Eco. The app now records the slot's end time and the poll loop auto-reverts to the pre-force state once the window closes. Closes [#129](https://github.com/psylsph/home-energy-manager/issues/129).

## [0.38.1] - 2026-06-23

### Added

- **One-click "Submit a Support Bundle" from Settings.** If you raise an issue, the app can now assemble a diagnostic bundle from your current snapshot, the developer log ring, and your alert settings (with secrets stripped) and ship it to the maintainer over ntfy in a couple of clicks — no copying logs by hand. Choose a category, add an optional GitHub issue number for a deep link, write a short description, and hit submit. A 60-second cooldown stops accidental double-submits. Your inverter serial number and LAN host/port are never sent, period; a non-reversible fingerprint of the serial is embedded in the bundle id so the maintainer can correlate repeats from the same install without identifying you. Closes [#125](https://github.com/psylsph/home-energy-manager/issues/125).

- **Read-only API for external consumers like SolarWatch.** A second HTTP server (default port 7338) that serves only `GET /api/snapshot` with Bearer-token auth. Everything you can see in the dashboard — solar generation, battery state, grid import/export, home consumption — is exposed as JSON; nothing else is reachable from this server. Enable it from Settings → Developer: pick a key, pick a port, restart, and your LAN clients can poll the snapshot at `http://<your-hem-ip>:7338/api/snapshot` with `Authorization: Bearer <your-key>`. Addresses [#128](https://github.com/psylsph/home-energy-manager/issues/128).

### Fixed

- **Mobile layout overflows in tariff form, bottom nav, and History tab bar.** The tariff slot editor now reflows to two columns on narrow screens (Start/End on the left, Rate/Remove on the right) instead of overflowing, the bottom nav icons shrink on phones and scroll horizontally when there are too many panels to fit, and the History tab bar switches to a dropdown under the small breakpoint to match the time-range selector.

- **Headless mode on `.rpm` and AppImage installs now serves the web UI automatically.** Previously these installs ran in API-only mode (no dashboard) because the bundled frontend sat at the Tauri resource path (`/usr/lib/givenergy-local/dist/`), which the headless `--dist` search list never checked. The resolver now also looks there, so `.deb`, `.rpm`, and AppImage all serve the UI out of the box. If no `dist/` can be found at any of the search paths, the warning now lists every path it tried plus concrete remediation steps.

- **Modbus reconnects faster on a struggling dongle.** The per-request TCP timeout was 5s and the post-connect warmup was three full reads — both numbers originally chosen to absorb post-reconnect register garbage, which is now handled by the corruption-defence sanitizer. A failing session now reconnects in roughly a third of the time instead of sitting through 30–60s of cumulative timeouts. Closes [#127](https://github.com/psylsph/home-energy-manager/issues/127).

- **Read-only API: server now starts after upgrade and the Settings page keeps your key across restarts.** Two bugs that broke the read-only API on upgrades: existing `settings.json` files written before the feature shipped loaded with `api_port: 0` (because `serde`'s default for `u16` is `0`, not `7338`), so the startup check `api_port > 0` skipped the server even with a saved key; and the Settings page's GET `/api/settings` response didn't include `api_key` or `api_port` at all, so the form came back blank after restart. Both are fixed — existing users now find the API on by default if they had a key saved, and upgrading shows the saved key in the field.

## [0.38.0] - 2026-06-23

### Added

- **Local weather integration with Open-Meteo.** The History page's
  Temperature tab now overlays the actual outside air temperature
  alongside your battery and inverter readings, plus a Battery − Ambient
  differential chart so you can see how much your battery is cooking
  relative to the weather outside. The app fetches the current ambient
  temperature every 15 minutes from the free, keyless Open-Meteo API and
  backfills historical data from the Open-Meteo archive (one calendar
  month per tick, resumable across restarts). A new Local Weather
  section in Settings takes a UK postcode (resolved to coordinates via
  api.postcodes.io) or manual lat/lon for users outside the UK or on a
  self-hosted Open-Meteo instance, with a one-click "Backfill History"
  button that runs in the background and reports progress as it goes.
  Addresses [#121](https://github.com/psylsph/home-energy-manager/issues/121).

### Changed

- **Settings page reordered into a logical flow.** The sections used
  to be numbered inconsistently (two "4"s, a jump from 5 to 7) and the
  grouping was muddled — optional hardware (EV Charger) sat in the
  middle of the getting-started flow, and the data-enrichment sections
  (Tariffs, Weather) were buried after the display settings. The page
  now runs setup-first (Inverter, Remote Access), then how the app runs
  (App), then data sources (Tariffs, Weather, Notifications), then
  display (Panel Controls), with optional and advanced sections
  (EV Charger, Developer) pushed to the bottom. Only the order and the
  section-comment numbers changed — no content was rewritten.

## [0.37.4] - 2026-06-23

### Added

- **Read-only URL (`?RO`) for sharing the dashboard with the family.**
  The Settings page → Remote / Mobile Network Access section now
  shows a read-only version of the LAN URL with `?RO` appended.
  Visiting the URL with that flag hides the Control and Settings tabs
  from the bottom navigation in the visitor's browser, and the flag
  is pinned in localStorage so it stays hidden across reloads. The
  owner's browser is unaffected — each browser keeps its own setting.
  Intended for a household-shared dashboard link (e.g. for a partner
  or kids) where the goal is to prevent accidental changes, not
  security. Display-only, trust-based — no server-side enforcement.
  Closes
  [#114](https://github.com/psylsph/home-energy-manager/issues/114).

## [0.37.3] - 2026-06-23

### Fixed

- **Sanitizer false-positive spam on common transitions.** Five
  patterns the corruption-defence layer was wrongly flagging: a
  poisoned grace-period baseline making daily counters log
  "jumped too fast" for ~30 s after every reconnect; battery waking
  up from idle (0 W → 3 kW) tripping the rate-check fraction gate
  against a zero base; single-phase consumption wobble (5 ticks of
  derived-counter drift) flagged as corruption; the 99 → 100 SOC
  rounding tick while charging being rejected; and the rate check
  re-spamming every 3 s while the inverter consistently reported a
  new steady state. A consecutive-correction release now settles
  sustained transitions after three cycles, and the SOC and daily-
  counter carries-forward are gated on `prev` being meaningfully away
  from the boundary so legitimate rounding ticks are accepted.

### Changed

- **Downgraded a handful of `WARN` logs to `INFO`** for sanitizer
  cases that turn out to be false positives in practice (rate-check
  jumps, daily/lifetime energy decreased/jumped-too-fast, and the
  soft-over-limit "out of range"). Genuine corruption signals —
  int16 saturation, absolute-range violations, slot-time corruption,
  and the hard limits on grid voltage / battery temperature —
  stay at `WARN`.

## [0.37.2] - 2026-06-22

### Added

- **Connection-lost notifications.** Settings → Alerts now has a
  "Connection Lost" toggle. When enabled, you'll get a notification
  through the same channel you already have set up (Telegram, ntfy,
  or Pushover) the moment the app drops contact with the inverter,
  plus a follow-up when it comes back. Fits well with the
  push-notification setup for battery warnings — if the dongle dies
  overnight, you'll know before the morning kettle. Closes
  [#115](https://github.com/psylsph/home-energy-manager/issues/115).

## [0.37.1] - 2026-06-22

### Added

- **Longer refresh interval options.** Settings → App now offers 30 s,
  45 s, and 60 s alongside the existing 5/10/15/20 s buttons. Helpful
  for users on borderline dongles that wedge under a tight poll loop
  (the Modbus application processor is more forgiving at slower
  cadences, and the in-loop zombie-dongle watchdog has a longer grace
  window to ride out transient slow responses).

### Fixed

- **Tariff slot editor was over-restrictive.** Adding a new window
  locked both the new row's start and end times: the start `<select>`
  was disabled for all non-first slots, and the end `<select>` was
  capped at the next slot's start. You can now edit a non-first slot's
  start directly (constrained between the previous slot's end and this
  slot's end), and an intermediate slot's end is freely selectable up to
  `23:59`. Changing a start cascades backward to the previous slot's
  end, mirroring the existing forward cascade for end changes — the
  day stays tiled automatically.

- **Battery energy didn't reset at midnight for Today / 24h.** The
  inverter's `today_*_kwh` counters reset at UTC midnight, but the
  history repair compared timestamps using local-day boundaries. In
  timezones east of UTC (e.g. BST, UTC+1) a reading at 23:30 UTC falls
  on the next local day, so the repair saw the 00:30 UTC reset as a
  "same-day decrease" and carried yesterday's final counter value into
  today. The repair now compares UTC dates. The History page chart
  also shifts fetched timestamps from UTC to local time so the reset
  appears at 00:00 on the local-time X-axis; readings from 00:00–01:00
  that still carry yesterday's values are trimmed from the Today view.

## [0.37.0] - 2026-06-22

### Added

- **Multi-window time-of-use tariffs.** The flat peak/off-peak rate is
  gone. You can now define up to six rate windows for import and export
  separately, which unlocks Octopus Flux, Cosy, Agile, and similar
  tariffs. The Settings page has a slot editor; existing two-rate
  settings.json files migrate transparently on first load. History cost
  charts, the daily HTML report, and the Telegram `/today` summary all
  pick up the new rate automatically.

- **"Start on Login" toggle.** Settings → App now has a switch that
  registers the app to launch when you log in, matching whatever your
  OS's "Startup apps" panel would do (registry entry on Windows,
  LaunchAgent on macOS, `.desktop` file on Linux). Headless / Pi installs
  hide it because the systemd service is the equivalent there. Fixes
  [#117](https://github.com/psylsph/home-energy-manager/issues/117).

- **Temperature tab on the History page.** New chart tab alongside
  Battery, Solar, Grid, Home and Cost. Plots inverter and battery
  temperatures and a derived `Battery − Inverter` differential so you
  can see how the two thermal paths drift apart through a charge cycle.

### Improved

- **"Today" tiles show the full energy balance.** The Status page used
  to display a single "Consumption" figure, which silently hid today's
  net battery charge. The tile grid is now six cells — Solar, Home Use,
  Battery Charged, Battery Discharged, Import, Export — that balance:
  `home_use + charge − discharge ≈ solar + import − export`. Each tile
  has a tooltip explaining what it includes, and the energy-balance
  formula is shown under the grid. Closes #122.

- **Control page section renamed.** "Battery & Power Limits" → "Battery
  and Power Controls". The `&` no longer breaks up the sentence.

- **Control tab is hideable.** Settings → Panel Controls → Panel
  Visibility now lists the Control tab alongside the other bottom-nav
  tabs, so users who don't use manual override can hide it. Fixes #120.

- **Tariff slots use real clock times.** The final slot's `end` is now
  `"23:59"` instead of the sentinel `"24:00"` (which isn't a real time
  and required special-case handling everywhere). Old `"24:00"` shapes
  in settings.json migrate transparently on read.

### Fixed

- **External links open in your default browser.** Settings → About and
  the Telegram / ntfy / Pushover help URLs were opening inside the
  WebView2 process on packaged builds because `tauri-plugin-opener` was
  only initialised in debug mode. The plugin is now registered
  unconditionally and the About link is a button that calls the existing
  `openExternal` helper. Fixes
  [#118](https://github.com/psylsph/home-energy-manager/issues/118).

- **`POST /api/reconnect` resets the zombie-dongle back-off.** If you
  clicked Reconnect while the poll loop was deep in a long
  zombie-dongle back-off sleep (up to 10 minutes), it only triggered
  one extra poll before falling back asleep. The reconnect handler now
  also bumps the outer back-off counter so the next retry happens
  immediately.

- **Power-balance cross-check stops false alarms on legitimate fast
  transitions.** The rate-based smoother (added in 0.36.3) was correctly
  rejecting dongle corruption spikes but was also catching fast but
  physically valid transitions — most noticeably an EV charger ramping
  in over a single three-second poll, which would log a spurious
  `home_power jumped too far` warning and hold the home-load figure at
  the previous value for one cycle. The new cross-check runs after the
  per-field absolute and rate checks and uses the energy-balance
  identity `home = solar + battery − grid` to identify the field that's
  actually inconsistent with the other three. When exactly one field
  disagrees with the rest, that field's rate sanitisation is undone and
  the raw reading is restored. It can only undo a rate sanitisation
  (never add a new one), it's gated on a 2 kW residual and 1 kW
  per-field movement so genuine corruption where all four fields
  disagree together is left alone, and it's skipped during the
  post-connect grace period and on gateway/EMS installs where
  `grid_power` is derived from the same identity.

## [0.36.3] - 2026-06-22

### Improved

- **Better protection against sudden power spikes from the data adapter.**
  The app now catches readings that look plausible on their own but jump
  unrealistically fast between updates — for example solar power leaping
  from 2 kW to 7 kW in a single three-second poll. Both values are within
  the normal range, but such a rapid swing is physically impossible and
  was passing through the existing checks. The new rate-based filter holds
  the previous reading for one cycle, then lets the real value through
  once it catches up. This mirrors the multi-layer corruption defence used
  by GivTCP.

## [0.36.2] - 2026-06-21

### Fixed

- **Three-phase battery power derating setting now read correctly.** The app
  was polling the register but silently discarding it, so the battery power
  cutoff percentage never appeared on three-phase models. It's now decoded
  properly.

- **Three-phase battery maintenance mode now read.** The register was in the
  polled range but wasn't being decoded, so maintenance mode (off / discharge /
  charge / standby) was invisible on three-phase models.

- **Battery secondary capacity register now decoded.** The app now reads the
  second design capacity value from the battery management system, which can
  help detect calibration drift between the two capacity registers.

- **Meter neutral-line current now read.** External CT clamp meters report
  neutral-line current on a dedicated register that the app was skipping. It's
  now decoded alongside the phase currents.

## [0.36.1] - 2026-06-21

### Fixed

- **All-in-One charge power limit reverting to maximum.** On All-in-One
  inverters, setting a lower charge power limit (e.g. 3 kW) would appear to
  work briefly, then silently jump back to the full 6 kW. The app was
  mistakenly reading the charge limit from a register that only applies to
  AC-coupled inverters; the All-in-One uses a different register that was
  being overwritten. Charge and discharge power limits now stay where you set
  them on All-in-One models.

- **Scheduled charge target jumping back to 4%.** When configuring a charge
  schedule slot with a specific target state of charge, the target would
  sometimes snap back to 4% on the next poll. The inverter reports "no target
  set" as a zero in the per-slot register, which the app was treating as a
  valid minimum value (4%) instead of falling back to the global target. Slot
  targets now fall back correctly to the global charge target when the
  inverter hasn't echoed a per-slot value.

- **All-in-One charge schedule not honouring the target SOC.** Configuring a
  charge slot with a target below 100% on an All-in-One inverter would charge
  to 100% anyway — the app wasn't writing the global target register that the
  All-in-One keys off. The global target is now written alongside the
  per-slot value so the charge stops at your chosen level.

### Added

- **Comprehensive register audit documentation.** Added a detailed comparison
  of how every inverter, battery, and meter register is interpreted across the
  app, GivTCP, and the community reference library. This internal reference
  documents every known difference and confirms the sign conventions, scaling,
  and register addresses are correct.

## [0.36.0] - 2026-06-21

### Added

- **Pushover** as a third notification channel alongside Telegram and ntfy.
  Pushover is a paid-once-per-platform push notification service that
  requires two credentials — an App API Token (register your own application
  at <https://pushover.net/apps/build>, per Pushover's guidance for
  distributed OSS apps) and your account's User Key. Alerts and all-clear
  notifications fan out to all three channels in parallel; the daily
  consumption report remains Telegram-only for now. Closes #101.

## [0.35.0] - 2026-06-21

### Added

- **Force Charge / Discharge Duration control** under Battery and Power
  Controls. A slider (1–1440 minutes, default 30) sets how long the Quick
  Action buttons should force the inverter to run. Persisted to
  localStorage. Matches GivTCP's behaviour where the user picks a
  duration and the inverter auto-reverts when the slot ends.

- **Stop Force Charge** button now restores the inverter to its pre-force-charge
  state instead of switching to Eco mode (which left the user's discharge
  schedule silently disabled and a Max-Power user stuck in Eco). The
  pre-state is captured on Force Charge start and replayed on Stop, mirroring
  GivTCP's `forceCharge`/`FCResume`. Restores `HR_ENABLE_CHARGE`,
  `HR_ENABLE_CHARGE_TARGET`, `HR_ENABLE_DISCHARGE`, `HR_CHARGE_TARGET_SOC`,
  `HR_CHARGE_SLOT_1_START/END`, and `HR_BATTERY_POWER_MODE` to their prior
  values. Three-phase models also restore `HR_3PH_FORCE_CHARGE_ENABLE` and
  `HR_3PH_AC_CHARGE_ENABLE`.

- **Stop Force Discharge** button now restores the inverter to its
  pre-force-discharge state, mirroring GivTCP's `forceExport`/`FEResume`.
  Restores both discharge slots, the discharge rate, the enable flags, and
  the battery power mode.

- **`POST /api/control/force-charge/stop`** and
  **`POST /api/control/force-discharge/stop`** endpoints. Both return 400
  if no force operation is in progress (defensive — won't clobber a
  working schedule if the user double-clicks).

- **Force Discharge now honours the duration slider.** Previously the
  Quick Action always wrote a 00:00–23:59 discharge slot. Now the
  discharge slot is `now → now+minutes` (or 3PH equivalent), matching
  GivTCP's `forceExport` `set_mode_storage(discharge_slot_1=TimeSlot{now, now+exportTime})`.
  The no-body path still produces a full-day slot for backward
  compatibility with any existing callers.

- **`battery_power_mode` on `InverterSnapshot`** (HR 27 raw value).
  Required to restore the user's pre-force-charge power mode (0 = export,
  1 = eco) on Stop. Default 1 (eco) on uninitialised snapshots for safety.

### Tests

- Added 17 vitest tests for the `forceDuration` helpers (label
  formatting, slider clamping, localStorage round-trip).
- Added 16 Playwright mock-based E2E tests in `e2e/force-stop.spec.ts`
  verifying the exact Modbus register writes produced by Force
  Charge/Discharge start and stop, including the silent-disable
  regression for `HR_ENABLE_DISCHARGE` and the slot-restoration
  ordering.
- Added 8 Playwright simulator-based E2E tests in
  `e2e/local-force-stop.spec.ts` and 8 in `e2e/local-force-duration.spec.ts`
  exercising the start→stop flow against the real GivEnergy simulator
  (full Modbus TCP stack on port 18899).
- Added a `Force Charge` / `Force Discharge` revert-independence
  Rust test (22 force-related Rust tests in total, all passing).

## [0.34.3] - 2026-06-21

### Fixed

- **Gateway battery power direction is now correct.** On Gateway (parallel
  AIO) installs the battery flow arrow, the `battery_power` value, the
  derived grid power and the per-AIO power figures were all inverted
  relative to real hardware. A user on v0.34.2 reported the classic symptom
  (issue #78): solar 6.3 kW and home 0.6 kW, yet the app showed the battery
  *discharging* at −5.5 kW with 11.2 kW grid export — physically impossible,
  since export cannot exceed solar + battery discharge.

  **Root cause:** the GivEnergy gateway's `p_aio_total` register (IR 1702)
  and the per-AIO `p_aioN_inverter` registers (IR 1816–1818) use the
  **opposite** wire sign to a standard inverter's `p_battery` (IR 52): raw
  **+ = charging**, − = discharging. GivTCP confirms this by negating the
  value (`GivTCP/read.py:1556`: `Battery_Power = -GEInv.p_aio_total`). The
  v0.32.0 sign-convention change mapped these verbatim on the (incorrect)
  assumption that the gateway shared IR(52)'s + = discharge convention. The
  decoder now **negates** `p_aio_total` and the per-AIO registers on decode so
  HEM's internal + = discharge convention matches the rest of the app. This
  also makes the derived grid-power balance (`solar + battery − home`)
  produce sensible figures again. (Issue #78.)

## [0.34.2] - 2026-06-20

### Fixed

- **Total Throughput and Battery Life Remaining rows on the Battery page
  are now hidden on AC-coupled and All-in-One inverters.** GivEnergy
  firmware does not populate any lifetime throughput register on these
  models, so the v0.34.0 behaviour of showing a dash for an empty meter
  was misleading — it suggested a bug rather than a missing firmware
  feature. The rows now hide entirely when the meter is empty, matching
  the behaviour on a fresh hybrid install before any charge cycle has
  completed.

## [0.34.1] - 2026-06-20

### Added

- **Inverter age / operating hours on the Inverter page.** The page now
  shows how long the inverter has been running, decoded from the
  inverter's internal work-time counter and rendered as a friendly age
  like "3y 4m". The exact hour count is shown next to it (for example
  "29 400 h") so you can see the raw figure too. The row is hidden on
  inverters that haven't reported a value yet.

### Changed

- **Battery Mode on the Inverter page is now shown as Upper Camel Case**
  (for example `EcoPaused`, `TimedExport`) instead of the raw
  `eco_paused` / `timed_export` enum values from the backend. Other
  pages that display battery mode keep their existing labels.

## [0.34.0] - 2026-06-20

### Added

- **Emergency Power Supply (EPS) toggle on the Control page.** Owners of
  AC-coupled, AC three-phase, and All-in-One inverters can now turn EPS
  (backup power during grid outages) on and off from the app. Previously
  the inverter could do this from its own display, but the app had no way
  to control it.

- **EPS power shown on the Battery panel.** While EPS is actively feeding
  the backup loads during a grid outage, the Status and Battery pages now
  display the live EPS power below the main battery Power reading. The
  row appears only when EPS is doing real work, so it stays hidden during
  normal grid-connected operation and on inverters that don't support EPS.

### Changed

- **EPS and battery lifetime rows use a dash for missing data instead of
  hiding.** The "Total Throughput" and "Battery Life Remaining" rows on
  the Battery page now show a dash when the inverter hasn't reported a
  value yet, rather than disappearing entirely. This makes it clearer
  that the meter is empty rather than the battery having done no work.

### Fixed

- **EPS toggle is only shown on inverters that support it.** DC hybrids
  and pure three-phase inverters don't have an EPS output stage, so the
  firmware silently ignored HR 317 writes and the toggle did nothing.
  The toggle is now hidden on those models, and the backend API returns
  a clear error if the endpoint is hit manually. EPS remains visible for
  AC-coupled, AC three-phase, and All-in-One inverters.

## [0.33.2] - 2026-06-20

### Fixed

- **Gen1 Hybrid daily battery energy now uses the alternative registers.**
  Some Gen1 firmware populates `IR(36)/IR(37)` with 0 while the real daily
  battery charge/discharge values live in `IR(183)/IR(182)` (the reference
  library's `alt2` source). The single-phase poll block now reads
  `IR(180-183)`, and the decoder routes daily battery energy by device type:
  Gen1 Hybrid uses the alt2 registers, while all other single-phase models
  continue to use `IR(36)/IR(37)`. `today_consumption_kwh` is recomputed from
  the routed values so the dashboard consumption figure is also correct on
  affected Gen1 systems.

## [0.33.1] - 2026-06-20

### Fixed

- "Send Test Notification" button now activates when only ntfy is configured (no Telegram required)

## [0.33.0] - 2026-06-20

### Added

- **Persistent rotating log files.** App output is now written to a
  daily-rotated file at `~/.givenergy-local/logs/app.log.YYYY-MM-DD`
  (`%USERPROFILE%\.givenergy-local\logs\` on Windows) in addition to the
  existing in-memory ring buffer shown in the developer console. Previously
  logs were kept only in memory and lost on every restart, with developer mode
  merely surfacing that ephemeral buffer. Each day produces one bounded file,
  and files older than 14 days are pruned on startup so total disk usage stays
  capped. The file layer defaults to INFO level (more verbose than the terse
  WARN console/ring streams) and runs independently of developer mode.

## [0.32.1] - 2026-06-20

### Fixed

- **ntfy push notification configuration is now always visible when alerts
  are enabled.** Previously the ntfy topic field, Copy button, and server
  field were hidden behind an inverter-serial check, so users who enabled
  alerts before connecting to an inverter (or with a non-reporting device)
  saw only a "Connect to an inverter to generate your ntfy topic" message and
  had no way to configure ntfy. The topic is now an always-visible editable
  field that auto-fills from the inverter serial when connected and can be
  set manually at any time. Also removed the silent auto-save `useEffect`
  that could clobber a manually-entered topic.

### Changed

- Updated the Windows security notices in `README.md`, `INSTALL.md`, and the
  release workflow. The installer is scanned clean by VirusTotal; the old
  `Trojan:Script/Wacatac.C!ml` false-positive wording and the SignPath
  Foundation code-signing plan (application rejected) have been removed, and
  users are now asked to report any antivirus warning as a security
  vulnerability via the GitHub issues page.

### Docs

- Fixed all markdown lint errors across the documentation (`PROBLEM.md`,
  `ROADMAP.md`, `INSTALL.md`, `README.md`, and the `gateway-design/` notes) so
  `npm run lint:md` passes clean.

## [0.32.0] - 2026-06-20

### Fixed

- **Battery power sign convention now matches the GivEnergy app and the
  givenergy-modbus / GivTCP reference libraries.** `battery_power` is now
  **positive when discharging** and negative when charging (previously the
  opposite). Raw register values from IR(52) (single-phase), IR(1136-1139)
  (three-phase) and IR(1702) (`p_aio_total`, Gateway) are mapped verbatim
  onto `battery_power` instead of being negated. Internal derivation
  formulas, `BatteryState`, frontend display signs, history charting and the
  Power page integration have been flipped consistently. This fixes the
  inverted battery power reported by Gateway users (issue #78); display
  values for already-working inverters are unchanged.

- **Single-phase home consumption is now read directly from the inverter
  instead of being derived.** `home_power` now uses IR(42) `p_load_demand`
  (the inverter's independently-sensed busbar load) as its primary source,
  falling back to the `solar + battery − grid` balance only when that
  register returns 0. The derived identity disagreed with the measured load
  in roughly two-thirds of poll cycles (a real conversion-loss residual), so
  the Status page's radial energy-flow diagram now agrees with GivTCP and the
  GivEnergy app. This brings single-phase in line with the three-phase
  (IR 1089-1090 `p_load_all`) and Gateway (IR 1618 `p_load`) paths, which
  already read authoritative load registers.

- **"PV Energy Today" no longer over-reports on single-phase inverters.**
  The daily solar total now prefers the per-string registers IR(17)/IR(19)
  over IR(44), giving a value 5–10% lower that matches the GivEnergy app and
  other third-party monitors. A one-time history-database repair also
  reconstructs corrupted or stuck cumulative `today_solar_kwh` rows from the
  recorded `solar_power` samples; the database is backed up first and the
  repair runs only once (gated by a flag in the `meta` table).

- **Spurious PV2 readings on single-string inverters are suppressed.** When
  no second string is fitted, PV2 voltage and current are both zero and the
  PV2 power field is now forced to zero so leftover register garbage cannot
  inflate the solar total.

- **Export Paused mode now actually pauses discharge.** Engaging the
  "Paused" battery mode now writes `enable_discharge = 0` and clears the
  discharge slots, instead of leaving discharge running.

- **Alert configuration is now restored on startup.** Persisted alert
  thresholds and notification settings are applied to the live alert engine
  during startup, so alerts fire immediately after launch instead of only
  after the settings were next saved.

### Added

- **Dedicated `home_energy_today_kwh` field** for home consumption energy.
  The Status page "Consumption" tile and the History "Load Energy Today"
  chart now use this field. A one-time database backfill copies legacy
  `today_consumption_kwh` values across so existing historic chart data is
  preserved. The conditional "(excl. EV)" suffix has been dropped from the
  Consumption tile label.

- **Docker "Today" chart no longer starts at 01:00 during BST.** In
  headless/Docker mode the history "Today" window is computed server-side
  with `chrono::Local`, but the `debian:bookworm-slim` image has no timezone
  data, so it fell back to UTC and the day boundary landed at 01:00 local
  time in zones east of UTC (e.g. BST). The image now ships `tzdata`, and
  `docker-compose.yml` mounts the host's `/etc/localtime` read-only so the
  container inherits the host's timezone without needing `TZ` set at all.
  An optional `TZ` override (commented in the compose file) takes precedence
  when the host has no `/etc/localtime` or a different zone is desired.

### Changed

- History charts with kWh units now show one decimal place on the Y-axis and
  tooltips instead of rounding to a whole number.

### Tests

- Added dedicated sign-convention tests covering every code path that
  participates in the battery-power convention (single-phase, three-phase,
  Gateway, derived home/grid formulas, invalid-version guard), plus tests
  for the new IR(42) home-power source and its zero-value fallback.

## [0.31.8] - 2026-06-19

### Fixed

- **Telegram poller no longer reuses stale pooled connections** (fixes the
  recurring `Telegram poll error: timeout: global` logged roughly every 5
  minutes on NAT'd / containerised networks). The Bot API agent now pins
  `max_idle_connections` and `max_idle_connections_per_host` to `0`, so every
  poll opens a fresh TCP+TLS connection that is too young to have been reaped
  by a middlebox's idle-state garbage collector. (TCP keepalive would have
  been the more efficient fix, but ureq 3.x keeps its `TcpTransport` in a
  private module and exposes no public socket/transport hook, so it isn't
  reachable from application code without re-implementing the whole HTTP/1.1
  transport.)

- **Exponential backoff on repeated Telegram poll failures.** The poller now
  backs off `3 → 6 → 12 → 24 → 48 → 60s` (capped, then held) on consecutive
  transport failures, resetting to the 3s base cadence on the first success.
  This damps log spam and request rate during a sustained outage (revoked
  token, broken route, …) while still probing for recovery. The warning line
  now also reports the consecutive-failure count and the next-attempt delay.

- **Poll timeouts demoted from WARN to INFO.** A `getUpdates` timeout is now
  treated as benign — the Bot API's long-poll is *designed* to hold a
  connection open waiting for updates, so a timeout just means "no updates
  this cycle, retry," and is fully handled by the backoff. Timeouts are logged
  at INFO (below the default WARN console level, so the recurring
  `Telegram poll error: timeout: global` lines disappear from the dev console
  and stdout unless you bump logging to INFO). Genuine non-timeout failures
  (DNS, connection refused, an expired bot token returning HTTP 401, …) still
  log at WARN since they may need attention. Both severities still feed the
  backoff counter.

- **Frozen daily energy counters when the grace-period baseline was corrupted
  low.** The sanitizer's "jumped too fast" delta branch (both daily
  `today_*_kwh` and lifetime `total_*_kwh` counters) rejected an implausibly
  large jump and carried the previous value forward — but had no recovery
  path, so a single corrupted *low* grace-period baseline poisoned the field
  forever. Every subsequent real (higher) reading was also "too fast"
  relative to the stuck baseline, freezing the counter — e.g. on AC-coupled
  inverters `today_export_kwh` stuck at ~1.0 kWh while the inverter reported
  18.5, spamming `Daily energy jumped too fast - using previous` every poll
  cycle. Symptom: the Solar history "PV Energy Today (kWh)" flat-lined and
  the derived "Solar Today" / "Home Consumption" values were wrong, while
  instantaneous PV Power (W) looked fine. The branch now mirrors the existing
  decrease-branch release: after 10 consecutive jumps to the same raw value
  the baseline is accepted as the corrupted reading and the raw value is
  taken (logged at INFO), with the warning downgraded to DEBUG after 3 cycles
  while recovering. A genuine single transient spike is still rejected.

- **`ErrorBoundary` auto-retry now starts for errors present at mount.**
  `componentDidUpdate` never fires when a child throws on the initial render,
  so a page that threw on load showed "Will retry in 30s" but the countdown
  never ticked (only the manual "Retry now" button worked). The countdown is
  now also started in `componentDidMount`. Every route is also now wrapped
  structurally via a single `page()` helper, so a route can no longer be
  added without an `ErrorBoundary`.

### Changed

- **History charts no longer invent non-monotonic values when repairing
  cumulative-counter spikes.** `removeSpikes()` now carries the previous good
  value forward for cumulative daily counters (`today_*_kwh`) instead of
  interpolating the midpoint of their neighbours — a synthetic value that
  broke monotonicity and corrupted per-bar kWh deltas and derived cost.
  Instantaneous rates and gauges (power, voltage, SOC) still interpolate,
  where a midpoint is the least-bad estimate.

- **Single-phase poll trims 58 unused registers per cycle.** The `input_180`
  block now reads only IR 180/181 (the two alternative battery lifetime
  totals the decoder consumes), not the full 60-register window — IR 182-239
  are absent from the authoritative register map for every model.

## [0.31.7] - 2026-06-19

### Added

- **Notification setup guide.** New `NOTIFICATIONS.md` with step-by-step
  instructions for Telegram and ntfy, from creating a bot to receiving the
  first alert.
- **FAQ entry.** *"How do I set up Telegram or ntfy notifications?"* links
  to the new guide.
- **Settings page link.** A "Setup guide ↗" button next to the Notifications
  section opens the guide directly.

## [0.31.6] - 2026-06-19

### Fixed

- **Raspberry Pi `.deb` package now includes the frontend `dist/` directory.**
  The headless binary (`givenergy-local --headless`) on ARM `.deb` installs was
  running in API-only mode because the Vite-built frontend wasn't bundled at a
  path the binary searched. `tauri.conf.json` now uses `deb.files` to place
  `dist/` at `/usr/share/givenergy-local/dist/`, which matches the Docker
  convention and `resolve_dist_dir()`'s search order.

### Changed

- **Lint fixes:** `useWebSocket.ts` window-assignment wrapped in `useEffect`;
  `SettingsPage.tsx` added missing `useEffect` deps (`url`, `useRef` for ntfy
  topic guard).

## [0.31.5] - 2026-06-18

### Fixed

- **macOS minimum version now explicitly set to 10.15 (Catalina).** The app
  bundle now declares `minimumSystemVersion: "10.15"` so macOS shows a clear
  error dialog on older systems instead of a blank white screen. The blank
  screen was caused by modern JavaScript syntax (optional chaining, nullish
  coalescing, etc.) that Safari 12 on macOS 10.14 (Mojave) cannot parse.

## [0.31.4] - 2026-06-18

### Added

- **Telegram `/report` command.** Send `/report` in your Telegram chat to
  receive yesterday's full consumption report as an HTML document (tap to open
  — includes charts, hourly breakdowns, totals). The caption shows the same
  plain-text summary as a `/today` reply.

### Changed

- **Daily consumption report now actually delivers.** The HTML report was
  previously generated at the configured time but silently discarded — the
  underscore in `let Some(_report_body)` meant it was never sent to Telegram.
  It now sends the report as a document attachment via `sendDocument` with the
  plain-text summary as the caption.
- **Daily summary no longer shows misleading `0.0 kWh off-peak`** when no
  structured tariff (with off-peak window) is configured. The peak/off-peak
  breakdown line is hidden unless the off-peak window is set in Settings →
  Tariff.

## [0.31.3] - 2026-06-18

### Removed

- **WhatsApp alert channel.** The experimental WhatsApp (QR-pairing) alert
  delivery has been removed. It never worked reliably: a freshly-linked
  companion device cannot establish Signal Protocol sessions with the other
  devices of the *same* account it was paired to, so alert messages were
  accepted by WhatsApp's server but silently dropped ("session … not found",
  only `sender` receipts, never `delivered`). This is a limitation of the
  unofficial WhatsApp Web protocol (the same affects Baileys/whatsmeow), not a
  bug we could fix in app code. **Telegram and ntfy remain the recommended,
  reliable alert channels** — ntfy in particular is free, needs no second phone
  number, and delivers push notifications to your lock screen. The
  `whatsapp-rust`/`wacore` dependencies and the custom `whatsapp-store.db`
  backend were removed along with the `/api/whatsapp/*` endpoints and the
  Settings → WhatsApp pairing UI. The project **no longer requires a Rust
  nightly toolchain** (stable is now used in CI).

### Added

- **Solar Clipping alert.** A new alert fires when solar generation is
  sustained above a user-configured manual ceiling, indicating the inverter is
  likely curtailing output. Set the ceiling (in watts) under Settings → Alert
  Triggers & Cooldown → Solar Clipping; set to your inverter's rated AC output.
  Like the hardware battery warning, it requires **3 consecutive cycles** of
  agreement before firing, so a momentary cloud-edge spike above the ceiling
  does not trigger it. Disabled by default (ceiling 0). The ceiling is a
  manual value because the inverter's own limit is not always reliably
  available, and for external-CT-sourced PV there is no nameplate at all.

### Changed

- **Settings → Alert Triggers layout tidy-ups.** The "Cooldown" field is now
  a "Cooldown Timer" heading with the value entry below it; the cooldown and
  solar-clipping value fields are now aligned and equal-width; the
  "Battery temperature alerts only work with inverters that report
  temperature…" notice moved to sit as a sub-heading under "Battery
  Temperature & SOC" where it belongs; the About link now points to
  <https://psylsph.github.io/home-energy-manager/>.

## [0.31.2] - 2026-06-18

### Fixed

- **Telegram bot commands delayed by minutes, or delivered in a burst.** The
  Telegram poller runs a single sequential loop (`sleep → getUpdates → reply`)
  and the `getUpdates` call used the default ureq client with **no client-side
  timeout**. The `timeout=10` query parameter only governs the *server-side*
  long-poll, not the client read. When the held-open connection stalled at the
  network layer (common in containerised/Docker deployments via DNS or MTU
  quirks), nothing could rescue it — the poller froze for the OS-level TCP
  timeout (minutes), while every command sent during the stall queued at
  Telegram and then arrived in a single scrambled burst once the connection
  recovered.

  All Telegram Bot API HTTP calls now go through a shared `ureq::Agent`
  configured with a 20s end-to-end timeout (`timeout_global`). A stalled call
  now dies after 20s and the poll loop continues immediately, so command
  latency is bounded (~23s worst case) instead of minutes. The 20s limit
  comfortably exceeds the 10s server-side long-poll, so behaviour is unchanged
  when the network is healthy. The shared agent also pools connections,
  removing the per-call TLS handshake overhead.

## [0.31.1] - 2026-06-18

### Fixed

- **Spurious "Battery Over-Temperature" alert on transient reads** — the alert
  fired from a single corrupted read of the inverter's hardware warning
  register (IR 57), which is not otherwise sanitised. This caused reports like
  an over-temp warning firing at 21.5°C with the threshold set to 45°C: the
  alert wasn't gated by the °C setting at all. The flag now requires
  3 consecutive cycles of agreement before firing, so a one-off garbage read
  can't trigger it.

### Changed

- **Renamed the alert to "Inverter Battery Warning"** — it was confusingly
  labelled "Battery Over-Temperature", which users conflated with the °C-based
  "Battery Temperature High" alert (the one the 45/50°C threshold actually
  controls). The renamed alert is the inverter/BMS's own hardware warning flag
  and is intentionally independent of the configured temperature limit, so a
  genuine device warning always gets through.

## [0.31.0] - 2026-06-18

### Added

- **More Telegram bot commands** — alongside `/status`, the bot now responds to:
  - `/today` — today's energy summary with a peak/off-peak cost split derived
    from your configured tariffs and net cost.
  - `/battery` — overall battery state plus per-module BMS detail (SOC, voltage,
    temperature, capacity, cycle count).
  - `/mode` — current battery mode, reserve/target SOC, charge/discharge rates,
    and active automation flags (Cosy/Agile/auto-winter/load limiter).
  - `/version` — app version, device type, inverter serial, and ARM/DSP firmware.
  - `/help` — lists all available commands.
- **Command menu autocompletion** — the bot registers its commands with Telegram
  on startup, so typing `/` in the chat suggests the available commands.

### Security

- **Telegram bot now allowlists the configured chat** — previously `/status`
  replied to *any* chat that messaged the bot. Commands now only execute for
  the chat id set in `telegram_chat_id`; all other chats are silently ignored.
  This is a prerequisite for adding inverter control commands safely.

## [0.30.0] - 2026-06-18

### Added

- **ntfy push notifications** — a new notification channel alongside Telegram
  and WhatsApp. Free via ntfy.sh, install the app on your phone and subscribe
  to your auto-generated topic. The topic name is based on your inverter serial
  so it's unique to you. Shown with a copy button for easy setup.
- **Alert logs now visible at default log level** — successes, failures, and
  debounce suppression all log at `warn` level so you can see what's happening
  without changing `RUST_LOG`.

### Fixed

- **Grid Offline alert now matches the Status page** — the Status page banner
  fires on `grid_loss || !grid_online`, but the alert only checked `grid_loss`.
  If the AC voltage register showed no grid but the consensus flag was off, the
  alert stayed silent. Now both conditions trigger a notification.
- **Toggling alerts now takes effect immediately** — saving alert settings
  clears the debounce so re-enabled alerts fire on the next poll cycle without
  waiting for the cooldown to expire.

### Changed

- **Cooldown moved to Alert Triggers section** — renamed from "Other Alerts"
  to "Alert Triggers & Cooldown" to make clear the cooldown applies to all
  channels, not just Telegram.
- **ntfy listed before WhatsApp in Settings** — with a recommendation badge
  since WhatsApp pairing can be unreliable for self-send delivery.
- **Removed Solar Clipping and PV String Loss alerts** — both were unreliable
  and produced false positives.

## [0.29.0] - 2026-06-18

### Fixed

- **Grid Offline alert now matches the Status page** — the Status page banner
  fires when the grid drops (either `grid_loss` or `!grid_online`), but the
  alert only checked `grid_loss`. If the consensus flag was off but the AC
  voltage register showed no grid, the alert stayed silent while the banner
  screamed. Now both conditions trigger a notification.
- **Toggling alerts now takes effect immediately** — saving alert settings
  clears the debounce so previously-fired alerts re-trigger on the next poll
  cycle. No more toggling off/on and waiting 30 minutes.
- **Alert logs now visible at default log level** — send confirmations,
  debounce suppression, and evaluation diagnostics all log at `warn` level
  instead of `info`, so they show up without changing `RUST_LOG`.

### Changed

- **Cooldown moved to Alert Triggers section** — renamed from "Other Alerts"
  to "Alert Triggers & Cooldown" so it's clear the cooldown applies to all
  channels, not just Telegram.
- **Removed Solar Clipping and PV String Loss alerts** — both were unreliable
  and produced false positives.

## [0.28.11] - 2026-06-18

### Fixed

- **PV String Loss false alerts** — the alert only checked PV power, so a
  string with voltage but low power (shading, breaker off) would falsely
  trigger "string lost". Now also checks voltage: if PV voltage is above
  50V the string is clearly connected and won't alert.
- **Developer mode toggle in E2E tests** — the toggle is a `<div>` element,
  not a `<button>`. Three inline test selectors were silently clicking nothing,
  causing 8 timeout failures. Fixed all three to target `div.cursor-pointer`.
- **Strict-mode selector violations** — 12 tests failed because Playwright
  found multiple matching elements (e.g. `text=1h` matching both an `<option>`
  and a `<button>`). Added `.first()` or more specific selectors throughout.
- **Outdated battery page references** — "Stored Energy", "Capacity" and
  "Available" test expectations removed — these labels were removed in a
  prior UI refactor. Replaced with checks for the SOC ring and Charged Today.
- **Filter placeholder ellipsis mismatch** — the Logs page input uses
  `Filter logs…` (Unicode ellipsis) but the test looked for three dots.
- **Removed Solar Clipping and PV String Loss alerts** — both were unreliable
  and produced false positives. Grid Offline, battery temperature, and SOC
  alerts remain.

### Changed

- **E2E test count now accurate** — many failures were false positives from
  stale selectors. All 22 failures fixed, 217 tests should now pass.

## [0.28.10] - 2026-06-18

### Fixed

- **Android build fails** — `WebviewWindow::set_icon()` is desktop-only in Tauri 2.
  Gated behind `#[cfg(desktop)]` so the Android APK build no longer fails.

## [0.28.9] - 2026-06-17

### Fixed

- **CI: tauri-cli install fails on latest nightly** — the `rustix` crate (a
  transitive dependency of tauri-cli) uses internal `rustc_layout_scalar_valid_*`
  attributes that newer nightly Rust rejects. Set `RUSTC_BOOTSTRAP=1` during
  `cargo install tauri-cli` to bypass the feature gate check.

### Changed

- **CI: Android APK now builds in parallel** — removed `needs: [build]`
  from the `build-android` job so it starts alongside desktop targets instead
  of waiting for them all to complete first.

## [0.28.8] - 2026-06-17

### Added

- **Persistent WhatsApp sessions** — pairing and Signal sessions now survive
  restarts. Uses a custom rusqlite-backed store (`whatsapp-store.db`) instead
  of the previous in-memory-only backend. No more re-pairing after every
  restart. The database is stored alongside settings.
- **Send retry with session warm-up** — the first message attempt after
  connecting can trigger the Signal pre-key exchange as a side effect.
  If it fails, the app retries up to 3 times with 3-second delays. This
  fixes the "session not found" errors where the initial sync hadn't
  completed.
- **Android APK build pipeline** — new `build-android` job in the release
  workflow cross-compiles with the Android NDK for `aarch64` and `x86_64`,
  producing APKs that run on Chromebooks via ChromeOS's Android subsystem.
  Requires Java 17, Android SDK, and the NDK (installed in CI).

### Fixed

- **Stale session database cleaned on logout** — when you unlink the device
  from WhatsApp, the stored session database is deleted so a fresh pairing
  starts cleanly next time.
- **Battery SOC chart showing 0–5000 scale instead of 0–100** — the
  shared Y-axis lock feature was applied to *every* history chart,
  overriding SOC's fixed `[0, 100]` domain with a shared ceiling computed
  from the largest value across all charts. The lock is now scoped to the
  Solar PV chart only; SOC stays fixed at `[0, 100]`.
- **Docker build failing on stable toolchain** — added `rustup toolchain
  install nightly && rustup default nightly` to the Docker build stage.
- **CI failing on stable toolchain** — switched `dtolnay/rust-toolchain`
  from `@stable` to `@nightly` in CI workflow.
- **regdump example broken after crate rename** — updated all `app_lib::`
  references to `givenergy_local::` in `examples/regdump.rs`.
- **Mobile layout broken in Settings alerts section** — simplified the
  Battery Temperature & SOC panel to a flat 2-column grid and fixed button
  sizing on narrow viewports.

### Changed

- **WhatsApp pairing now persists across restarts** — the amber warning
  about re-pairing has been removed from the Settings page. Pair once, it
  sticks until you manually unlink.

## [0.28.7] - 2026-06-17

### Added

- **Telegram Bot /status command** — send `/status` in your Telegram chat
  and the app replies with a live snapshot of your system (battery charge,
  solar generation, grid power, home usage).
- **WhatsApp native client (experimental)** — the app can now pair directly
  with your WhatsApp account (like WhatsApp Web). QR code in Settings, alerts
  delivered directly through WhatsApp. Note: you'll need to re-pair after
  every restart for now.
- **Choose where WhatsApp alerts go** — you now enter the phone number that
  should receive alerts (a different number from the linked account). Previously
  the app tried to send to itself, which silently failed.
- **"All clear" notifications** — when a triggered alert (e.g. high battery
  temperature) returns to normal, you'll get a resolution notification.

### Fixed

- **Battery SOC chart scale** — the battery charge chart was sometimes showing
  a 0–5000 scale instead of the correct 0–100%. This happened because a recent
  feature that locks the Y-axis on the solar chart was accidentally applying to
  all charts. It's now restricted to the solar chart only.
- **WhatsApp messages going nowhere** — the app was trying to send alert
  messages to its own WhatsApp account, which doesn't work (the encryption
  handshake hasn't completed for the freshly-linked device). Now messages go
  to the phone number you specify in Settings.
- **Reduced noise in the logs** — harmless WhatsApp encryption warnings
  ("Failed to encrypt for device") are now suppressed from the console output.
  They're expected behaviour with an in-memory session store.

## [0.28.6] - 2026-06-17

### Fixed

- **Cost calculation overcount from cumulative counter spikes** — when a
  dongle corruption spike hit `today_import_kwh`, the delta was zeroed but the
  `prev` value was updated to the spike. This permanently inflated the
  cumulative baseline, causing every subsequent bucket to compute wrong deltas.
  Now when delta > 2 kWh, `prev` is not updated at all. The next real reading
  produces a catch-up delta (capped at 2), then `prev` re-syncs. Spike damage
  is limited to at most one bucket instead of persisting forever.

## [0.28.5] - 2026-06-17

### Added

- **Lock Y-axis scale setting** — a new toggle in Settings → Panel Controls
  keeps chart vertical scales stable across time range switches. When enabled,
  the Y-axis ceiling is computed from the data maximum and the highest ceiling
  seen during the session is shared across all ranges (so switching from 1h to
  30d never shrinks the scale). Applied to the Solar tab's PV chart and the
  History tab's Solar PV chart. The SOC chart was already at a fixed [0, 100].
  ([#81](https://github.com/psylsph/home-energy-manager/issues/81))

### Fixed

- **Dongle memory-leak fingerprint detection missed 0xFFC0/0xFFE0 corruption
  patterns** — the `is_block_suspicious()` check only matched against 17 known
  fingerprint values at specific register positions. A different dongle memory
  region was producing corruption at 0xFFC0–0xFFE0 across multiple registers,
  which the fixed-position fingerprint missed entirely. Added a general
  heuristic: if 10+ registers in a 60-register block have values ≥ 0xE000
  (57344), the block is almost certainly leaked memory. This catches the
  0xFFC0/0xFFE0 pattern without needing to enumerate every possible corrupt
  value. ([#76](https://github.com/psylsph/home-energy-manager/issues/76))

- **Lifetime energy totals could decode as enormous values from uint32
  register misassembly during dongle corruption** — added a hard plausibility
  floor (`decode_lifetime_total_kwh()`) that returns 0.0 when the hi register
  exceeds 1000 (corresponding to > 6.5 GWh lifetime, impossible for
  residential). Applied to all 12 lifetime total decode sites across single-
  phase, three-phase, and Gateway decoder paths. The sanitizer catches these
  anyway, but the decoder-level check prevents the f32 value from entering the
  pipeline in the first place.

- **AC charge/discharge limit carry-forward logged at WARN instead of INFO**
  — when the AC config block (HR 300-359) is briefly unavailable, the system
  correctly preserves the previous limit value. The logging was at WARN level,
  filling the developer console with noise on every transient skip. Changed to
  INFO so it only shows at the INFO capture level.

## [0.28.4] - 2026-06-17

### Fixed

- **Full-day discharge slots (00:00–23:59) incorrectly treated as "suspiciously
  small" and replaced with previous slot values** — the slot sanitizer was
  checking only whether the start time was ≤ 00:10, not the actual duration.
  A valid force-discharge or timed-export window spanning the full day was
  overwritten with the previous slot, making force discharge look like it
  briefly applied then reverted. Now checks duration (must be ≤ 10 minutes)
  in addition to start time. ([#82](https://github.com/psylsph/home-energy-manager/issues/82))

- **Pause Battery button showed success but inverter kept exporting** — the
  "Eco Paused" action was clearing charge/discharge flags and restoring eco
  mode, but never raising the SOC reserve to 100%. The inverter returned to
  eco mode with a 4% reserve and continued discharging. Now writes reserve=100
  so the battery actually stops exporting. ([#82](https://github.com/psylsph/home-energy-manager/issues/82))

### Changed

- **Force Charge now writes an active charge slot when minutes are provided**
  — matching GivTCP's working implementation, the backend accepts an optional
  `{ minutes: N }` body and writes a charge slot covering now → now+N minutes
  before setting the enable charge flags. Without a slot, some hardware would
  show the button state as active but never actually begin charging.
  ([#82](https://github.com/psylsph/home-energy-manager/issues/82))

- **Discharge slot hint now clarifies client-local storage** — the yellow
  callout in Eco mode now says "Slots are saved only to this device/client
  until you switch" instead of "saved to the inverter", since edits are held
  in browser localStorage until Timed mode is activated.
  ([#82](https://github.com/psylsph/home-energy-manager/issues/82))

## [0.28.3] - 2026-06-16

### Fixed

- **Charge slot target SOC silently dropped on AC-coupled/Gen1/Gen2 inverters**
  — the per-slot `target_soc` slider in the Charge Schedule editor was only
  persisted to the inverter on models with extended schedule slots (Gen3+
  hybrid, three-phase, AIO, HV Gen3). On AC-coupled, Gen1, and Gen2 models
  the value was accepted by the UI and the response was "Saved", but neither
  `enable_charge_target` (HR20) nor `charge_target_soc` (HR116) were ever
  written — the battery would always charge to 100% regardless of the slider
  position.
  
  The backend now writes the target SOC to the standard HR116 register and
  sets `enable_charge_target=1` when saving a charge slot with an explicit
  target below 100% on these models. For `target_soc=100` ("charge to full")
  the existing behaviour is preserved (flag cleared, no write).
  ([#82](https://github.com/psylsph/home-energy-manager/issues/82))

- **Discharge slot target SOC slider shown on unsupported models** — the
  target SOC control in the Discharge Schedule editor was displayed on all
  models, but only takes effect on inverters with extended schedule slots
  (Gen3+ hybrid, three-phase, AIO, HV Gen3, Gen4). On AC-coupled, Gen1, and
  Gen2 inverters there is no register to write a per-slot or global discharge
  target SOC, so the slider was silently inoperative. It is now hidden on
  models where `max_discharge_slots <= 2`.

## [0.28.2] - 2026-06-16

### Added

- **Unit-test infrastructure for React hooks** — `vitest` + `@testing-library/react`
  `jsdom` for component-level unit tests. Run with `npm test` (`vitest run`)
  or `npm run test:watch`. Separate `vitest.config.ts` keeps the production Vite
  config untouched.
  - First test suite: `src/hooks/useAction.test.tsx` with 9 tests covering
    loading/success/error timing, render stability, cycle repeats, and the
    timeout cleanup behaviours below.

### Fixed

- **Uncontrolled timeout in `useAction()` hook** — the feedback-clearing
  `setTimeout` was not tracked, causing:
  - Stacking on rapid button clicks (multiple timeouts racing to update state).
  - `setState` on an unmounted component if the component unmounted while a
    timeout was pending.
  
  The hook now uses a `useRef`-tracked timer that is cleared on every new
  request and on unmount (`useEffect` cleanup, which only calls `clearTimeout`
  — never `setState` — so it does not trip the `react-hooks/set-state-in-effect`
  lint rule). Extracted to `src/hooks/useAction.ts` for testability.

- **Gen3 Hybrid (0x20xx) false positive grid-loss detection** — the standard
  detection path used OR logic (`system_mode == OffGrid || no_utility_bit`),
  causing transient register fluctuations to trigger false `grid_loss = true`
  even when grid AC voltage/frequency readings showed the grid was present.
  
  All non-AC device types now use the actual grid voltage/frequency readings
  as a corroborating AND check: both the software register(s) AND the electrical
  readings must agree before grid loss is reported. This aligns the single-phase
  path with how three-phase and Gateway models already work, and mirrors the
  AC-coupled voltage/frequency approach.

## [0.28.1] - 2026-06-16

### Fixed

- **AC-coupled inverters show false "Grid power lost" alert** — v0.26.3
  switched grid-loss detection to use the `system_mode` register (IR 49), which
  is correct for hybrid inverters but causes AC-coupled models to falsely
  report grid offline during normal operation. AC-coupled now uses the actual
  AC voltage and frequency readings to determine grid presence, matching the
  same approach used by three-phase models.
  ([#83](https://github.com/psylsph/home-energy-manager/issues/83))

## [0.28.0] - 2026-06-16

### Added

- **Panel Graphs controls in Settings** — the Settings page's "Panel
  Visibility" section is now a broader "Panel Controls" section with two
  sub-sections. The existing nav-panel visibility checkboxes move under a
  "Panel Visibility" heading, and a new "Panel Graphs" sub-section adds:
  - A **Show Graphs** toggle that hides/shows the trend charts on the
    Battery and Solar tabs.
  - A **Time Scale** selector (Today / Rolling 24H) that switches those
    same charts between a calendar-day view and a rolling last-24-hours
    view.
  Both preferences are remembered per-device (localStorage) and apply
  instantly — no restart or save needed.
  ([#81](https://github.com/psylsph/home-energy-manager/issues/81))

### Changed

- **Battery/Solar tab charts honour the new Panel Graphs settings** —
  `BatterySocChart` and `SolarPowerChart` now read their time scale from the
  store (Today vs Rolling 24H) instead of being hardcoded to today, and
  query the history backend with the appropriate rolling flag. Their titles
  update to match (e.g. "SOC Today" / "SOC — Last 24h"). The Power and
  History graphs are untouched.

## [0.27.0] - 2026-06-16

### Added

- **Solar Power Today chart on the Solar tab** — replicates the History →
  Solar "PV Power (W)" chart, pinned to today, so the Solar tab now carries
  its own solar-output trend. PV2 auto-detects from history (no second
  string shown for single-string owners). The Power and History solar
  graphs are untouched. ([#81](https://github.com/psylsph/home-energy-manager/issues/81))
- **SOC Today chart on the Battery tab** — replicates the History → Battery
  "SOC %" chart, pinned to today, giving the Battery tab a SOC-over-time
  trend that the Status page doesn't have. ([#81](https://github.com/psylsph/home-energy-manager/issues/81))
- **Shared post-query spike filter** — `removeSpikes` and
  `SPIKE_THRESHOLDS` (previously module-local in `HistoryPage.tsx`) moved to
  `src/lib/chartSeries.ts` so every chart that renders raw polled series
  applies identical spike filtering.

### Changed

- **Bottom navigation order** — Solar now appears before Inverter, matching
  the left-to-right status-gathering flow. ([#81](https://github.com/psylsph/home-energy-manager/issues/81))
- **Default window width** reduced from 980 to 850 px.

### Fixed

- **Register-corruption saturation values are never released** — the
  register sanitizer now treats int16-saturation power readings (|v| ≥
  32 000, the documented dongle memory-leak fingerprint of ±32767) as never
  legitimate: they're always replaced with the previous reading (or
  sign-preserved clamped to the limit if there is none) and never accepted
  after the 10-cycle suspect window. Previously a stuck `32767` would be
  permanently accepted after ~10 min and poison the history database and
  UI. Complements the existing block-level fingerprint check.
- **Control commands route from a single consistent device-type view** —
  every control handler (charge/discharge rate, reserve, force
  charge/discharge, pause, slot set) now derives its AC-coupled vs
  three-phase routing flags from one locked snapshot view via new
  `latest_device_type` / `device_type_flags` helpers, instead of locking
  the snapshot twice independently. The previous double-lock could race
  with the poll loop (the snapshot updates between the two locks) and pick
  the wrong register set, writing to single-phase registers on a
  three-phase unit or vice versa.

## [0.26.3] - 2026-06-16

### Fixed

- **Inverter fault detection uses authoritative registers** — grid loss,
  inverter trip, and battery over-temperature are now decoded from the
  inverter's self-declared status registers instead of the unverified
  IR(40) fault-word bits (whose bit layout givenergy-modbus documents
  as "not verified against official firmware docs"). The previous
  implementation keyed on the wrong bits (bit 8 = "Inverter Current
  Fault" rather than bit 7 = "No Utility", etc.).
  - `grid_loss` now uses **IR(49) `system_mode` == OFF_GRID** (the
    `WorkMode` enum) as the primary signal, corroborated by the IR(40)
    bit 7 "No Utility" fault bit.
  - `inverter_trip` now uses **IR(0) `status` == FAULT** (the `Status`
    enum).
  - `battery_over_temp` now uses **IR(57) `charger_warning_code` == 1**.
- **All register writes routed through the encoder whitelist** — the
  Eco-mode and PauseBattery discharge-slot clearing, and the charge-slot
  force-charge-flag clearing, now go through the encoder's
  `SAFE_WRITE_REGS`-validated commands instead of constructing raw
  `RegisterWrite` structs that bypassed the security invariant. A new
  `ClearChargeTargetFlag` command and `clear_discharge_slot_writes()`
  helper centralise this.
- **Configuring a charge schedule slot no longer leaves force-charge
  asserted** — clearing the stale charge-target flag (HR 20) when a
  schedule charge slot is enabled prevents `snapshotForceCharge`
  (`enable_charge && enable_charge_target`) from staying asserted.
- **Three-phase PauseBattery now fully resets export state** — clears
  force charge/discharge + AC charge flags and restores Eco power mode
  in a single validated `ThreePhaseCosyExit` batch (previously left the
  `HR_BATTERY_POWER_MODE` write and three-phase flag clearing as
  separate raw writes).
- **Grace-period baseline survives all-NaN readings** —
  `GraceCumulativeSamples` cumulative-counter fields are now `Option<f32>`;
  fields whose median can't be computed (every grace sample was `NaN`)
  are left untouched instead of poisoning the delta-check baseline with
  `NaN`.

### Changed

- **Deduplicated app startup** — extracted shared `init_tracing()` and
  `initialize_app_state()` helpers so the Tauri-windowed `run()` and
  headless `run_headless()` paths can no longer diverge (they had
  already started to, e.g. `blocking_lock()` vs `.lock().await`).
- **Solar page PV layout** — the PV1 card now spans the full width when
  no PV2 string is connected, instead of rendering an empty "No PV2
  input detected" placeholder card.

### Removed

- Obsolete ADR `why-gateway-is-not-the-right-approach-for-parallel-aios.md`.

## [0.26.2] - 2026-06-16

### Fixed

- **Gateway display cleanup** — battery voltage, current, temperature,
  inverter temperature, PV voltage, and module count now show `—`
  instead of `0.0` / `0` on the Status, Battery, Inverter, and Solar
  pages when the data isn't available from the Gateway.
- **formatVoltage / formatCurrent** now return `—` for NaN values
  (matching the existing formatTemp behaviour).

## [0.26.1] - 2026-06-16

### Changed

- **Battery node colour reflects SOC** on the energy flow diagram — the
  battery lozenge border and its SOC/mode text now change colour based on
  battery level: green (≥50%), amber (20-49%), red (<20%).
- **Status page layout** — Today summary panel moved to the left, Battery
  panel to the right (swapped positions).
- **Energy flow node unit text** — third row (unit/device type) made bold
  and slightly larger; dropped down 4px for better spacing. Unit text
  colour now matches the node accent colour instead of secondary grey.

## [0.26.0] - 2026-06-15

### Added

- **GivEnergy Gateway support** *(experimental)* — first-class support for the
  GivEnergy Gateway (DTC 0x7001, serial prefix `GW`), a system controller
  / AC distribution hub that manages up to 3 All-in-One battery units.
  - **Polling & decoding**: reads the Gateway's unique Input Register bank
    (IR 1600-1859) for grid voltage, PV generation, house load (excl. EV
    charger), aggregate battery SOC/power/energy, and per-AIO detail.
  - **Power-flow diagram**: integrates into the existing live flow diagram
    with correct sign conventions, including grid power derived from energy
    balance (the Gateway has no direct grid-power register).
  - **Identity & diagnostics**: device detail card showing software version
    (GA000009+), V1/V2 firmware variant, work mode, configured vs online
    AIOs, per-AIO SOC/power/serial/energy, and decoded fault codes.
  - **Control path**: full schedule, mode, and rate-limit control via the
    three-phase register set (HR 1110/1108/1109/1111, HR 1113-1121,
    HR 1122/1123) — matching the GivTCP reference implementation.
  - **10-slot scheduling**: support for extended charge/discharge schedules
    with per-slot target SOCs (slots 3-10 via HR 240-299).
  - **History**: daily and lifetime energy totals chart correctly via the
    Gateway's authoritative registers.
  - **Smart features**: Agile Octopus and Cosy tariff integrations both
    route through the correct three-phase force-charge/discharge registers.
  - **UI indicators**: "house load excludes EV" hint on the consumption tile;
    battery temperature and per-cell data noted as unavailable (requires
    direct AIO connection, not yet supported).

### Changed

- **`supports_schedule_slots()`** — Gateway now returns `true` (was in the
  batteryless exclusion set), enabling schedule-slot configuration.
- **`uses_three_phase_schedule_slots()`** — now includes Gateway, routing
  all slot, force-charge, and rate-limit commands through the three-phase
  register map.

### Fixed

- **`formatFrequency`** — now returns `—` (em dash) for NaN / Infinity
  values instead of displaying "NaN Hz".

## [0.25.3] - 2026-06-15

### Fixed

- **Window opens at the top of the screen** — the app no longer centres
  itself on an OS-calculated screen position. Instead it opens at the
  top-left of the primary monitor, preventing the bottom edge from being
  hidden behind the taskbar on 1080p displays. Also requests focus so the
  window appears in front of other windows when launched. (#79)

## [0.25.2] - 2026-06-15

### Fixed

- **Stale frontend after upgrade** — `index.html` and other non-hashed
  static files now include `Cache-Control: no-cache` headers, so the
  embedded WebView always revalidates before serving cached content.
  Previously the absence of any caching directive allowed the WebView's
  heuristic cache to reuse a stale `index.html` across app restarts after
  an upgrade, which pointed at the old version's hashed asset names and
  showed the previous UI until the user force-refreshed (Ctrl+F5). Vite
  content-hashed assets under `/assets/` are marked `immutable` with a
  year-long expiry since their filenames change whenever the content does.
  (#80)
- **Date picker closes when a day is selected** — on both the History and
  Power pages, the native date/month picker now auto-dismisses as soon as
  you pick a day, but stays open while browsing months or years (the old
  blanket blur closed it during navigation as well).

## [0.25.1] - 2026-06-15

### Changed

- **Inverter clock moved to the Inverter tab** — the inverter's wall-clock
  time has moved out of the top bar and into the bottom of the Device Info
  panel on the Inverter tab, where it sits next to the other device details.
- **Status page battery panel now matches the Battery tab** — the Status
  page battery card is now the same detailed panel used at the top of the
  Battery page (power, voltage, current, temperature, mode, reserve, and
  today's charge/discharge energy).
- **Battery and Today cards are now equal height** on the Status page when
  shown side by side.
- **Top bar content is now vertically centred.**

### Fixed

- **"Discharged Today" no longer wraps** in the battery panel — the label
  column now sizes to fit.
- **Tighter energy flow diagram** — cropped the empty space above and below
  the power-flow symbols on the Status page.

## [0.25.0] - 2026-06-15

### Added

- **Inverter clock shown in the top bar** — The inverter's own wall-clock
  time now appears under the connection status, exactly as the inverter
  reports it (no timezone conversion). Handy for spotting clock drift or a
  DST mismatch that could throw off your charge schedules.
- **Step through periods on the Power tab** — The Power page now has the
  same Older / Newer buttons as the History page, so you can look back at
  previous hours, days, weeks, or months.
- **Date picker for the current period** — On both Power and History, the
  period label is now a date picker for the Today and Month ranges. Pick a
  day or month to jump straight there instead of tapping Older over and
  over.

### Fixed

- **"Today" charts no longer start at 1am on remote servers** — If you run
  the app headless or in Docker and view it from a different timezone, the
  Today view was querying the server's idea of "midnight" while showing your
  browser's midnight — so every Today chart started an hour out. The browser
  now tells the server exactly which window to query, so the data always
  lines up with the axis you see, regardless of server timezone.

### Changed

- **Battery page now shares the Status page's battery panel** — same
  component, consistent layout.
- **Cold-battery warning added to the Status page.**
- **Slightly shorter default window height.**

## [0.24.x] - 2026-06-01

### Changed

- **Energy flow diagram redesigned for mobile** — new X-shaped layout with
  lozenge-shaped nodes, bigger symbols and fonts on phones, and clearer
  flow direction (a `-` prefix shows when the grid is exporting or the
  battery is discharging). Battery mode and SOC merged into one row.
- **Energy flow symbols now respect light mode** (previously stayed dark).
- **Power report relabelled "Consumption Report"** (rich layout kept).
- **Clearer CSV/PDF export confirmations** ("downloaded to Downloads").
- **Windows installer security notice** documenting the unsigned-MSI
  SmartScreen warning and a recent Defender false positive.

### Fixed

- **Fewer false data-corruption warnings** — daily consumption is derived
  from several registers that can wobble by a tick or two; tiny wobbles are
  now treated as noise instead of corruption. Repetitive corruption warnings
  are also downgraded after the first few, and a near-zero baseline clamp bug
  was fixed.
- **Grid power no longer rejected during EV charging** — ceiling raised from
  ±10 kW to ±15 kW (a 100A fuse allows well over 10 kW).
- **SOC=100 only rejected when actually charging hard** (threshold raised
  from 500 W to 2000 W — gentle top-balancing is normal).

## [0.23.x] - 2026-06-01

### Added

- **Grid loss, inverter fault & battery over-temperature detection** —
  surfaced as a persistent red banner across the app, an inline warning on
  the Status page, and optional browser notifications (Settings toggle) with
  restoration messages.

### Changed

- **Windows releases dropped the experimental MSIX path** and ship the
  supported MSI installer only.

### Fixed

- **Force Discharge / Stop Charge now actually stop** — they restore Eco
  mode instead of pausing, which had left the inverter exporting to the
  grid. Fixes
  [#72](https://github.com/psylsph/home-energy-manager/issues/72).

## [0.22.x] - 2026-06-01

- Briefly added a Windows MSIX release asset, then restored the MSI-only
  Windows build after the MSIX bundle target broke release CI.

## [0.21.x] - 2026-06-01

### Added

- **Read-only GivEnergy EV Charger monitoring** — local Modbus polling of
  the GE EV charger on port 502, with live updates and a Home → EV branch on
  the energy-flow diagram. Optional charger address + network scan in
  Settings.
- **Developer-only BMS diagnostics** on the Battery page (raw per-module
  status/warning registers).

### Changed

- Advanced port fields hidden unless Developer Mode is on.
- ROADMAP expanded with multi-zone tariff and scheduling plans.

### Fixed

- **EV charger polling compatibility** — correct unit id and
  GivTCP-compatible state mapping.

## [0.20.x] - 2026-06-01

- **Power report relabelled "Consumption Report"** (KPI cards, breakdown
  charts, highlights, and bucket table all kept).
- **Clearer CSV/PDF export confirmations** ("downloaded to Downloads").

## [0.19.x] - 2026-06-01

### Added

- **Power page exports** — CSV and printable PDF/HTML reports for the
  selected range, with KPI cards, breakdown charts, highlights, and
  estimated kWh totals.
- **Smarter external meter detection** — keeps retrying for up to 17 minutes
  for LoRA-linked meters that are slow to respond at startup.
- **Mobile time-range picker** — compact dropdown on phones, pill buttons on
  wider screens.

### Changed

- **Faster three-phase polling** — drops ~300ms of redundant register reads
  per cycle.
- **Gentler request pacing** on three-phase dongles (250ms gap between
  requests).
- **Quieter logging** — single dropped frames at debug, not warning.
- **Relaxed meter detection** accepts any non-zero voltage (was ≥100V).

## [0.18.x] - 2026-06-01

### Changed

- **Battery Calibration now checks the BMS firmware, not the inverter model**
  — what matters is the battery, not the inverter. Gen1/Gen2 batteries (BMS
  firmware below 3000) get the button; Gen3+ auto-calibrate via the BMS.
  Falls back to the old model check when BMS firmware isn't readable.

### Fixed

- **All-in-One control readbacks** — AC charge/discharge limits, export
  priority, EPS, and pause slot now show correctly instead of blanking out.

## [0.17.x] - 2026-06-01

A large series of releases focused on **HV/three-phase battery support,
chart reliability, and UI polish.**

### Added

- **HV stackable battery support** (GIV-BAT-*-HV): three-phase and HV
  inverters now show real battery readings via the BCU/BMU protocol, with
  per-cell voltage and temperature detail. The app also echoes dongle
  heartbeats so the socket no longer drops every ~9 minutes.
- **Panel visibility toggles** in Settings — hide Power, Battery, Solar,
  Meters, or History from the bottom nav.
- **Load Discharge Limiter** moved out of Developer Controls to the Control
  page (visible in Eco mode).
- **Clickable chart legends** (mute a series) and a **shared time range**
  between Power and History pages.
- **CT clamp configuration card** on the Meters page.
- **iOS / PWA polish**: Apple touch icons, standalone mode, safe-area
  insets, and a README guide for remote access via Tailscale.
- **`GET /api/logs?after=`** for incremental log polling.

### Changed

- **Battery temperature always comes from the BMS**, not the inverter's
  unreliable temperature register.
- **Cosy charging now writes into the inverter's own schedule** (survives an
  app crash) and preloads the next slot ahead of time.
- **SOC values below 4% corrected on read.**
- **Discharge schedule always visible**, even in Eco mode — edits are held
  locally until you switch to Timed mode.
- **Far fewer log messages by default** (WARN instead of INFO).
- **Refresh interval is now a button group** (5/10/15/20s).
- **Proper HTTP status codes** (400 vs 500) and settings saved to disk
  before the in-memory copy updates.

### Fixed

- **24h history chart now starts at local midnight** (was 01:00 in BST);
  short ranges still trim to the first data point.
- **Three-phase battery voltage** no longer stuck at 0V / 0°C, and no longer
  triggering false winter mode from missing data.
- **Gen3 charge slot 2** read from the correct extended register (was reading
  stale data). Fixes
  [#51](https://github.com/psylsph/home-energy-manager/issues/51).
- **Gen3 stuck in Timed mode** — switching to Eco now clears discharge slot
  registers. Charge slots no longer blank out after mode switches.
- **Cumulative-counter baselines self-correct** after 10+ consistent
  corrections instead of locking onto a bad value forever.
- **F5 refresh no longer 404s** — switched to a hash router. Fixes
  [#59](https://github.com/psylsph/home-energy-manager/issues/59).
- **`/api/logs` crash** on a partially-filled ring buffer, plus many
  read-path and sanitiser robustness fixes (frame resync, exception-code
  reading, HHMM validation, etc.).
- **Lots of performance work**: 60-register reads (was 20), settings loaded
  once per cycle, history queries moved off the worker thread.

## [0.16.x] - 2026-06-01

### Added

- **Status page shows the active Agile slot** ("Agile: charging" /
  "discharging").

### Fixed

- **Dongle comms completely rewritten** — a background listener now routes
  responses by content, so stray or wrong-device frames no longer cascade
  into mismatches and timeouts.
- **Cosy writes were silently failing** (a write-response matching bug) —
  fixed, along with crash recovery, mode-switch cleanup, and stop-charge
  button accuracy.
- **Settings file no longer corrupted** by concurrent writes (atomic save).
- **Chart lines now reach the axis** (x-axis starts at the first reading).

## [0.15.x] - 2026-06-01

### Added

- **Lifetime import/export totals** (Inverter page) with sanitisation.
- **Per-slot discharge target SOC** on extended-schedule models.
- **Agile price caching + rolling 24-hour window** so the forecast doesn't
  blank out when Octopus starts publishing tomorrow's data; auto-refreshes
  every 5 minutes.

### Changed

- Meters labels clarified (Import/Export Total).
- Note-box and callout text readable in light mode; active Agile slot
  highlighted with a pulsing red border.

## [0.14.x] - 2026-06-01

### Added

- **Charging Mode selector** — Standard / Cosy (beta) / Agile (beta).
- **Agile Octopus integration (beta)**: postcode → region detection, price
  thresholds, a colour-coded 12×4 forecast grid, and a backend state machine
  that auto force-charges/discharges based on price.
- **Cosy charging on three-phase inverters.**

### Changed

- **Force Charge / Discharge are toggle buttons** reflecting live state.
- **Pause Battery matches GivTCP** (clears charge + discharge flags; no
  longer sets SOC to 100%); status shows "Override" when forcing.
- Force charge/discharge now write the correct three-phase registers.

## [0.13.x] - 2026-06-01

### Added

- **Calendar month view** for history, plus Older/Newer paging.
- **Three-phase / HV dashboard support** — real solar, grid, battery and
  daily-energy values instead of zeros (model locked after first detection
  so a bad read can't flip it).
- **Three-phase schedule editing** (native registers + extended slots).
- **Smarter external-meter detection** (skipped on three-phase).

### Changed

- **Evenly-spaced chart labels** across all ranges; consistent app name
  ("Home Energy Manager").
- **Mobile-friendly Quick Actions** and larger tab-bar icons on phones.

### Fixed

- **Write framing bug** — every write was 36 bytes (a double CRC) and was
  silently ignored by the dongle, so commands didn't go through. Now correct
  at 34 bytes.
- Three-phase home power/consumption and daily solar totals (now read as a
  combined 32-bit value instead of summing two corruptible 16-bit
  registers). Fixes
  [#43](https://github.com/psylsph/home-energy-manager/issues/43).
- Three-phase firmware display. Fixes
  [#48](https://github.com/psylsph/home-energy-manager/issues/48).
- **Changing the refresh rate no longer drops the connection.**
- **Debian dock icon** now matches the app name.
- **Tests no longer touch your real settings file.**
- Cosy exit no longer traps you in Timed mode; Cosy survives a crash; tiny
  daily-energy dips no longer false-alarm.
- macOS DMG `/Applications` workflow with automated Gatekeeper handling.

## [0.12.x] - 2026-06-01

### Added

- **Schedule slot labelling gotchas explained**: Yellow warning banners now
  appear on the schedule page explaining that our slot 1/2 labels are swapped
  vs the GivEnergy Cloud app (the data is the same, only the names differ),
  and that older Gen3 firmware (below version 303) can't use slots 3-10.
  ([#41](https://github.com/psylsph/home-energy-manager/issues/41))
- **AC-coupled battery controls**: Charge/discharge limit sliders now use the
  correct 1-100% range for AC-coupled inverters (was 0-50%).
- **Three-phase battery controls**: Discharge limits, charge limits, SOC
  reserve, and force charge/discharge now work on three-phase and
  high-voltage hybrid inverters.
- **Both firmware versions shown**: Inverter details page now displays ARM
  and DSP firmware versions (helpful for diagnosing partial updates).
- **Smarter inverter detection**: Uses GivEnergy's standard address first,
  then switches to the model-specific one — fewer failed reads on connect.
- **Dongle memory glitch protection**: Recognises corrupted reads from the
  dongle's known memory leak and retries before showing garbage on screen.
- **No more flickering zeros**: When optional data times out, the last known
  values stay on screen instead of flashing to zero for one poll cycle.

### Changed

- **Clearer control labels**: "Battery Limits" → "Battery & Power Limits",
  "Reserve SOC" → "Minimum SOC". Sliders show kW alongside percentages.

### Fixed

- **macOS showing old interface after update**: The app now clears cached
  browser data on startup. If already affected, `Cmd+Shift+R` fixes it.
- **macOS release builds**: Fixed "Resource busy" errors during DMG creation
  on Apple Silicon. Builds now self-verify before uploading.
- **Bottom nav on small phones**: Tabs shrink to icons only on narrow screens.

## [0.11.x] - 2026-06-01

### Added

- **Light/dark mode toggle**: Header theme switch with persisted preference.
- **Roadmap document** so you can see what's planned next.

### Fixed

- **Gen 3 schedule slots 3-10 now actually work** — previously they only
  appeared in the UI but didn't write to the inverter.
- **History charts no longer show sudden mid-day dips**: Stale data is now
  smoothed out — only genuine midnight resets are shown. (#43)
- **Some hybrids showing wrong model**: Gen 1 inverters were being
  misidentified as Gen 3, showing incorrect battery/AC limits. (#40)
- **Mystery charge slots appearing**: A late dongle response mistaken for
  schedule data is now rejected. (#41)

## [0.10.0] - 2026-06-01

### Changed

- **Renamed to Home Energy Manager**: The app is now presented as "Home
  Energy Manager" instead of "GivEnergy-Local". Installer names, start menu
  entries, and browser tab titles all updated. The executable remains
  `givenergy-local` and existing settings/history are preserved.

### Fixed

- **Reserve SOC lower bound**: Consistently enforced at 4% (inverter-safe
  minimum), not 0%.

## [0.9.x] - 2026-06-01

*Heavy development period — lots of new features and fixes.*

### Major features

- **Solar page**: New navigation tab showing PV1 and PV2 input breakdown
  with bar chart and detail cards. PV2 only shown when active.
- **Inverter Details page**: New tab with every available field — model,
  firmware, serial, battery config, rates, modules, and feature status.
- **Human-readable model names**: Status page shows "Gen 3 Hybrid 8kW"
  instead of raw codes. All known GivEnergy models properly identified.
- **Cosy Charging mode**: Software-based charge scheduler — up to 3 slots
  with configurable times and target SOC. Now available to all users (no
  longer hidden behind Developer Mode). Shows "Cosy Charging" badge with
  pulsing green dot when active. Persists across restarts.
- **External CT meter data**: App probes for external clamp meters and
  displays per-phase readings in a new Meters tab.
- **Model-aware polling**: Gen3/AIO inverters automatically read extended
  schedule blocks. AC-coupled and three-phase models read their respective
  config blocks. 10-slot scheduling supported on compatible models.
- **CSV export**: History charts have a CSV button — downloads data with
  ISO timestamps, with native Save As dialog in browsers.
- **Battery calibration** (developer mode): Trigger BMS calibration cycle
  from the Control page.
- **Inverter reboot** (developer mode): Remote reboot button.
- **Multi-instance config**: Set `GIVENERGY_LOCAL_CONFIG_DIR` to run
  multiple copies with separate settings.
- **Linux ARM64 builds**: `.deb` for Raspberry Pi and other ARM Linux
  devices. RPM packages for Fedora/RHEL.
- **State of Health on Battery page**: Shows each module's health %
  (calibrated vs design capacity).
- **Dynamic log level control**: Developer console lets you switch capture
  level to DEBUG for detailed diagnostics.
- **Heartbeat handling**: App now responds to dongle heartbeats, preventing
  automatic disconnection after ~9 minutes.
- **Time-based energy counter sanitization**: Increase threshold scales
  with elapsed time (no more false rejections after a gap).

### Improvements

- **Complete rewrite of mode controls**: Simplified from 4 confusing modes
  (Timed Demand / Timed Export / Export Paused / Eco) to just Eco, Timed
  Discharge, and Paused.
- **Battery mode selector**: Eco/Timed toggle with contextual sub-buttons
  and tooltips explaining what each mode does.
- **Mode change feedback**: Shows "Applying…" message while waiting for
  inverter confirmation.
- **Schedule editors**: 1-minute resolution on time pickers (was 5-min).
  Start/End times side-by-side. Stack vertically on mobile.
- **Chart legends**: Multi-series charts now show colour-coded legends.
  Chart titles are bold and brighter.
- **TCP timeouts increased**: From 5s → 10s → 15s to handle slow dongle
  responses on WiFi bridges.
- **TCP keepalive enabled**: Dead connections detected promptly.
- **ErrorBoundary**: A crash on one page no longer takes down the whole app.
  Shows friendly error with auto-retry countdown.
- **SOC calculation**: Now trusts the inverter's register by default,
  falling back to capacity-weighted BMS aggregate only when needed.

### Schedule & slot fixes

- **No more force-charge when setting a schedule**: Slot settings no longer
  trigger immediate grid force-charge.
- **Slot disable detection fixed**: Uses zero-duration (00:00-00:00) not
  just start=0. Slots at 00:00-08:00 now correctly show as enabled.
- **Charging Cosy**: Now properly restores Eco mode between slots. Survives
  client restarts. Retries failed writes instead of giving up.
- **Gen3 per-slot target SOC**: Individual SOC targets for each schedule
  slot (independent of the global target).
- **Battery power reserve**: New control for minimum discharge power
  reserve (separate from SOC reserve).
- **AC-coupled improvements**: Export priority and EPS enable controls.
  Battery pause mode (HR 318-320). Exception 67 on register 32 handled
  gracefully.
- **Switching inverters no longer fails to reconnect**: Fixed race
  condition in settings version detection.
- **Toggle schedules no longer loses slot settings**: Only the master
  enable flag is written, not the slot times.
- **00:00→00:01 clamping removed**: Now sends 0 for 00:00 matching
  GivTCP exactly.

### Data integrity

- **Consumption always shows 0.0 kWh fixed**: Was reading the wrong
  register (AC charge today, not house consumption). Now computed from
  energy balance: solar + import − export − AC charge. (#30)
- **Import cost spikes fixed**: Three defense gaps closed — cost no longer
  jumps from 17p to £1.75 from a single corrupted reading. (#26)
- **Cost calculation improved**: Midnight rollover detection tightened
  (requires prev > 50 and raw < 10, not just any decrease).
- **History DB repair fixed**: Was corrupting midnight rollover values
  (e.g. 5 kWh → 150 kWh). Now correctly keeps the reset value.
- **Cumulative counter spike suppression removed**: Was blocking
  legitimate large increases after data gaps. MAX aggregation + poll
  sanitizer already handle corruption.
- **Ghost battery modules gone**: Probes validate serial, voltage, and
  capacity before accepting a module.
- **Battery module data disappearing fixed**: Last known-good data
  preserved until a fresh read replaces it.
- **Battery voltage sanitization**: Rejects impossible readings (>60V LV
  or >400V HV).
- **1-minute resolution on schedule timers** (was 5-minute steps).

### UI polish

- **State of Health on Battery page**: Each module shows health %.
- **Schedule slot editors**: Compact card design matching Cosy slots.
- **Schedule hidden during Cosy**: Both charge and discharge schedules
  hidden when cosy is active.
- **Mode display shows "Cosy" everywhere**: Status page, Battery page,
  and mode labels all say "Cosy" when the timer is active.
- **SVG crash on corrupted data fixed**: No more white/blue screen from
  React error #31.
- **ErrorBoundary with auto-retry**: 30-second countdown and "Retry now"
  button on any page crash.
- **Bold axis labels**: History chart ticks now correctly bold.
- **HTTP Port settings fixed**: Save button was invisible (wrong colour
  class), input had white border — both fixed.
- **Battery mode flicker fixed**: Requires 2 consecutive identical
  readings before accepting a mode change.
- **Slider sync**: Sliders re-sync from snapshot on tab switch (no more
  stale values).
- **Cold battery warning**: No longer shows at 0°C before data arrives.
- **Release download guide**: Table explaining which file to download
  for each platform.
- **Configurable HTTP port**: Run multiple instances on different ports.
- **unRAID Docker instructions**: Community-contributed guide.

### Infrastructure

- **Linux ARM64 builds**: `.deb` for Raspberry Pi, etc.
- **RPM packages**: For Fedora/RHEL/openSUSE.
- **macOS DMG build fixes**: Read-only mount, unmatched quote, hdiutil
  auto-appending .dmg extension — all fixed.
- **macOS launch.command**: Bypasses Gatekeeper on macOS 26.5+.

## [0.8.x] - 2026-05-01

*Data sanitisation and cost accuracy focus.*

### Major features

- **Peak/off-peak tariff support**: Separate rates for peak and off-peak
  periods with configurable time windows, for both import and export.
- **Auto-winter persistence**: Original register values saved to disk
  before winter mode activates, restored on restart.
- **History time window alignment**: Charts now align to hour/day
  boundaries for consistent data windows.
- **Multi-layer data sanitization framework**:
  - Absolute range checks on every reading (grid voltage 180-280V,
    frequency 45-55Hz, daily energy 0-200kWh, power ±10kW)
  - Time-based delta checks after 3-reading grace period
  - Monotonic increase enforcement for cumulative daily counters
  - Midnight rollover detection
  - Near-zero previous baseline handling
- **Cost graphs now accurate**: Switched from AVG to MAX aggregation for
  cumulative energy counters. Previously costs were inflated ~1000×.
- **Database repair migration**: Scans and repairs corrupted `today_*_kwh`
  values on startup.
- **Connected clients display**: Settings page shows IPs of all connected
  WebSocket clients.
- **FAQ.md**: Common problems guide covering firewall, LAN access, macOS.
- **launch.command**: Bypasses macOS Gatekeeper on 26.5+.

### Fixed

- **Cost graphs inflated ~1000×**: AVG aggregation of cumulative counters
  understated values; deltas amplified corruption. Now uses MAX.
- **Cumulative counters stuck at corrupted values**: The dongle returns
  garbage on first reads after connect. Now uses 3 warmup reads, resets
  snapshot on reconnect, applies grace period, and always runs absolute
  range checks.
- **Time-based threshold**: Increase limit scales with elapsed time
  (e.g. ~41 kWh after 4-hour gap, not just 2 kWh).
- **Grid voltage/frequency spikes**: 409V and 664V readings caught and
  replaced.
- **Screen flash on disconnect**: Components wrapped with `React.memo`.
- **Missing "Disconnected" broadcast**: Backend now sends Disconnected
  state via WebSocket.
- **macOS Gatekeeper**: App blocked when in /Applications on macOS 26.5+.
  Workaround: move to Desktop. `launch.command` helper provided.
- **LAN access in dev mode**: Axum server serves frontend from `dist/`.
- **Network Access shows LAN IP**: Displays actual LAN IP, not 127.0.0.1.

## [0.7.0] - 2026-05-01

- **Connected clients display**: Settings page shows WebSocket client IPs.
  Local connections labelled "This device".
- **FAQ.md**: Firewall, LAN access, macOS downloads, network scanning.
- **LAN access in dev mode**: Axum server serves frontend from `dist/`.
- **Network Access shows LAN IP**: Real LAN IP instead of 127.0.0.1.

## [0.6.0] - 2026-05-01

- **Developer Mode toggle**: Reveals a Logs page with scrollable,
  filterable backend output. Log capture, text/level filtering, auto-scroll.
- **Network discovery filtering**: Verifies GivEnergy protocol before
  listing a device (no more false positives from other port 8899 services).

## [0.5.x] - 2026-05-01

- **Live snapshot sanitization**: Physically impossible readings
  (battery >10kW, SOC=0 with live power, SOC=100 while charging) are now
  corrected before reaching the frontend, not just filtered from history.
- **BMS SOC validation**: Garbage BMS values rejected. Falls back to
  inverter SOC. Multi-battery SOC uses capacity-weighted average.
- **History recording guards**: Impossible readings no longer written to
  database. Existing garbage entries purged on upgrade.
- **Chart rendering**: Missing data shown as gaps (connectNulls), not
  zero — prevents misleading dips.
- **Battery mode label**: Shows current mode in the energy flow diagram.
- **Schedule slot time pickers**: Stack vertically on mobile (no overlap).
- **Copy URL button**: Works on non-HTTPS LAN contexts.

## [0.5.0] - 2026-05-01

### Added

- **History page**: 5 metric tabs (Battery, Solar, Grid, Home, Cost) with
  time-series charts. SQLite-backed storage. 7 time ranges (1h to 1y).
  Older/Newer navigation. Configurable import/export electricity tariffs.
- **Headless server mode**: Run without a window on Linux
  (`--headless`, `--port`, `--dist`).
- **98 Rust unit tests**.

### Fixed

- **Windows builds**: Frontend now served correctly in installed apps.

## [0.4.0] - 2026-05-01

## [0.3.0] - 2026-05-01

- Non-technical README with download links and quick start guide.
- DESIGN.md with architecture, protocol, and API reference.
- App version shown in Settings → About.
- Energy flow diagram: Home on left, Grid on right.

## [0.2.0] - 2026-05-01

- **Correct Modbus write protocol**: Now uses function code 6 with device
  address 0x11 (was 0x10 with 0x32). Per GivEnergy reference library.
- **Immediate write execution**: Control changes applied as soon as queued,
  not after the next poll cycle.
- **Write-safe whitelist**: Only known-safe registers can be written.
- **Stale frame drain**: Prevents corrupted reads after writes.
- **Faster failure on stubborn registers**: 6 retries with 2s delay
  (previously exponential backoff could block for minutes).
- **No more panic on port bind failure**: Logs error and continues.
- **All CI checks passing**: lint, typecheck, 94 Rust tests.

## [0.1.0] - 2025-05-01

### Added

- Real-time inverter monitoring: solar, battery, grid, home consumption.
- Radial energy flow diagram with live power flows.
- Battery page with per-module breakdown (cell voltages, temps, SOC, cycles).
- Battery mode control: Eco, Timed Demand, Timed Export, Pause.
- Charge/discharge schedule management with time slots and SOC targets.
- SOC reserve, charge rate, and discharge rate controls.
- Auto-discovery of dongle serial from response frame header.
- Network scanner for finding inverters on the LAN.
- WebSocket real-time data streaming.
- Persistent settings (`~/.givenergy-local/settings.json`).
- 94 Rust unit tests.
- Modbus polling resilience, stale response retry, TCP buffer drain.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
