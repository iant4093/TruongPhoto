# Desktop release checks

Use this checklist when a build changes the library schema, People grouping or local AI. Test on a copy of the library. An installer can replace the existing application even when its version contains `rc`.

## Build a local Windows candidate

Use the Node version in `package.json` and the Rust toolchain in `rust-toolchain.toml`. Run from the project root in PowerShell. Install the Tauri prerequisites and make FFmpeg and FFprobe available on `PATH` for the media tests. Choose an unused prerelease version.

```powershell
npm ci
npm run format:check
npm run lint -- --max-warnings 0
npm run typecheck
npm test
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

New-Item -Path target -ItemType Directory -Force | Out-Null
$localConfig = Join-Path (Resolve-Path target).Path 'candidate.json'
$candidate = @{
    version = '1.0.235-rc.1'
    bundle = @{ createUpdaterArtifacts = $false }
} | ConvertTo-Json
[System.IO.File]::WriteAllText($localConfig, $candidate)
npm run app:build -- --bundles nsis --ci --config $localConfig -- --locked
```

Check each command’s exit status. The local configuration skips updater signing and manifest generation. The build stages the chat runtime, FFmpeg tools and offline world map. It does not need model weights. With Cargo’s default output directory the installer is in `target/release/bundle/nsis`. A custom `CARGO_TARGET_DIR` changes that root.

On the first build, allow network access for missing or unverified helpers. The build checks the pinned versions and every file against `runtime-info.json` in each runtime directory. A changed pin or an incomplete cache triggers fresh staging. An older cache without a manifest is refreshed once. Find the previous files under `target/stage-*/previous`. Check the FFmpeg manifest’s `source` field before distributing a build. The Windows fetcher can use a checksum-verified rolling build if the provider removes the dated archive.

Keep the source and `dist` unchanged while Rust compiles the web interface into the desktop executable. If either changes during a build, rerun the release command. Extract the installer into an empty temporary directory with 7-Zip. Verify the runtime files against both manifests and the offline map against the checksum in `scripts/runtime-cache.mjs`. Tauri sets its bundle marker to `__TAURI_BUNDLE_TYPE_VAR_NSS` for NSIS, then restores `__TAURI_BUNDLE_TYPE_VAR_UNK` in the standalone executable. When comparing those executables, verify the exact marker difference and require all other bytes to match.

For a release build, keep updater artifacts enabled. The local release wrapper expects a newly built archive and its matching signature. On Windows it selects the NSIS installer for the requested version. Test the signed update path in a separate profile before publishing through CI.

## Hosted installer checks

Desktop CI checks the installed runtime manifests and files, FFmpeg, FFprobe, llama-server version output and the pinned map. The Windows check also verifies the hashes of installed helper files. Both installations must have the zscale and tonemap filters. On macOS the build also checks Info.plist, each helper’s deployment target and the installed library paths. Signing can change the bytes of bundled macOS binaries. Both jobs start the packaged desktop app, check its setup response and fetch the embedded page and JavaScript from the local server.

On pushes and manual runs, disposable GitHub-hosted desktops verify the digest and updater signature of two releases. Version 1.0.234 creates a schema 18 library and 1.0.309 creates a separate schema 21 library. Each has its own test account, favorite photo, saved Basic conversation and pinned person with one synthetic face embedding.

For each library, the new app must accept the same login, keep those records and the original photo intact, and find the face embedding in the original vector store on two consecutive launches. SQLite integrity and foreign key checks run after each launch. The rollback check opens a separate copy of the pre-upgrade data with the matching older executable, verifies the records, then checks the upgraded database again. Pull requests use a fresh library. These checks use no personal media or AI model weights.

## Check upgrade and recovery

1. Quit from the tray. Keep a matching copy of the old database, WAL files if present, vectors and configuration. Keep originals backed up separately. See [Backups and updates](ai-resources.md#backups-and-updates).
2. Install the previous version in a disposable account or VM. Use sample media and record counts for assets, faces, people and searchable images. Include one disconnected folder, a hidden profile, a manual assignment and a rejected merge.
3. Upgrade that installation and check the version in About. Reopen the app twice. Verify the totals, saved decisions, stack covers and folder access. A failed schema upgrade should leave the old schema intact.
4. Restore a paired snapshot in the disposable account. Check People and image search before resuming analysis. Restore a second, database-only snapshot with the vectors folder set aside. In Library health, queue repairs while paused, restart and check that the pause held. Resume with matching models and verify the face IDs, manual assignments, rejected merge and image search results.
5. Disconnect the backup folder after a successful copy. Confirm a failed attempt replaces the earlier success message with a single visible warning. Interrupt the response after a save and verify that history lists the new copy without an automatic retry. With one old test snapshot locked on Windows, check that the new receipt shows a cleanup warning. Release the lock and check rotation on the following backup.
6. Rehearse rollback with the previous executable and its matching pre-upgrade data. Using an older executable by itself does not reverse database changes.

## Check startup and status

- Open a disposable library with 96,000 unranked photos while automatic stack ordering is being updated. Compare with a second open after the work completes. Interrupt the first pass, reopen and confirm that the remaining ranks and group covers match an uninterrupted pass. Confirm that the timeline and sign-in remain responsive even while the database size is pending. Wait for a fresh size in Server Status.
- Delay Tailscale status in a test fixture. Check that the library and tray open, the link arrives when available and turning the link off removes the address and QR code. Test both an already connected window and a window that connects after the check finishes.
- Open Server Status with the keyboard. Tab and Shift+Tab should stay in the panel, and Escape should return focus to its opener. Reopen during the closing animation. Switch to a viewer profile and check the visible folder count without server hardware readings.
- With browser caching enabled, switch between photo conversations twice. An unchanged thumbnail should use the same versioned address as the timeline. Replace a watched photo with a same-size edit and rescan. Check the image in the open chat, after returning from Timeline, after reopening the saved thread and in the viewer. Compare desktop memory both with and without a tool repeatedly enumerating all accessible controls. Minimize through Windows, wait at least 30 seconds, then restore and navigate. Repeat for close to tray. Check WebView2 working set separately from private commit. Minimize with idle model release disabled and enabled. The model should stay loaded until its usual timeout with release disabled. With release enabled, allow any active reply to finish before checking that the model has unloaded.

## Check chat and People

- Delay a runtime status response past ten seconds. Confirm that the next status request succeeds and that a late response cannot replace it. Hide the window during a delay and check that polling stops. Delay the acknowledgement of Gaming or Unload AI past 30 seconds and verify a single change request, a clear warning and a fresh status read.
- Enter and leave Ask AI several times. A cold app should remain unloaded. On a narrow screen the resource status should be visible above the prompts. Verify that old messages and long result lists load on demand. Switch from People to Ask AI while a confirmation is still visible. Check that you can tap the input and Send, including at phone width with the keyboard open and a multiline draft.
- In a saved conversation with large photo grids, check that the latest reply is visible on opening and on returning from Timeline. Repeat at desktop and phone widths and in landscape. A new chat should open at the top. Throttle the connection, press Earlier messages, then scroll half a screen while the page loads. The same text and photos should stay under the pointer as the new rows appear. Repeat at the start of the conversation. Type a draft, open Timeline and return to the chat. Verify the draft remains and only the recent page of previews returns.
- Repeat the saved photo conversation check with system animations turned off, then on. At 1024 × 720 in Windows, leave Conversations open and use a thread with ten recent photo replies showing eight previews each. The bottom of the latest reply should be visible on first open, on returning from Timeline and after restoring the window from the tray. Test with a fresh page of thumbnails. With reduced motion, scrolling and opening Earlier messages must use the measured heights immediately.
- With several pages of earlier chat replies open, type a multiline draft. Check that the last reply stays visible. Scroll up and repeat. The earlier message should hold its position. Check desktop and mobile layouts, including a phone in landscape.
- Ask “Who is in my photos?” in a fresh session. Check the photo counts, then follow the folder suggestion. Ask for a full overview and repeat in reverse order. The overview should include dates and folder answers should include places. Repeat with a profile limited to one folder. Check that ignored faces stay out of both included and excluded person filters.
- In Mini view, open the QR panel and turn off Tailscale HTTPS in Settings. Check that the old address and code disappear. Repeat with mDNS discovery. A local-only server should show no advertised address, even when discovery is enabled. With multiple adapters, scroll to the last address and select it. Check the QR code, Gaming and Unload AI at 360 × 520 and on a shorter screen. An error should leave all actions within reach.
- On Windows, record the desktop process and child WebView2 processes separately after repeated visits to Ask AI, two seconds after closing to the tray and another 30 seconds later. Open the app again while it is still running. Check the same window and draft return, enter Ask AI and switch back to Timeline. Repeat from a hidden login start. Keep a transfer running for one of these tests and verify the resulting file.
- With spare GPU and memory capacity, send a local text query followed by an image query. Record process memory, committed memory and dedicated GPU usage before, during and after each turn. Check Stop during startup, Unload AI, the configured idle timer and closing to the tray.
- Drop a reply after the server has saved it. Verify that one question and one answer appear, including after reopening. Repeat with the history read also interrupted, reconnect and click **Retry**. The saved pair should appear exactly once. Ask the same question again after seeing the reply and verify the second pair. Send from a stale window and check that the latest conversation appears with the draft intact.
- Try **Stop** by click, keyboard and touch while the chat model is starting. The prompt should come back for editing. Confirm a single send and one matching cancellation, with no second send, and check that the runner stays stopped.
- With an older library that still needs thumbnail sharpness scores, switch to Gaming after the score count starts rising. Verify it stops rising after the current batch, Basic still works and the count resumes on a later pass after leaving Gaming.
- Switch to Gaming during a turn and during background indexing. Check that Basic search still responds, the chat process exits and active analysis stops. Exit Gaming and verify that a separate indexing pause stays in effect.
- With Fast or Smart installed in Balanced mode, use a test library containing two people with the same first name and a third person. Ask for the third person without one of the other two. Check the portrait picker, then the actual photos and applied filters. Check the same search with the full name. Both direct searches should keep a cold model unloaded.
- Try “Show photos of Alex, but not Chris” using two saved names. Confirm no model starts. With a new conversation, ask for a favorite beach trip last summer. Check the date and favorite filters, the beach subject and the absence of a camera sort. Repeat with 4,096 and 8,192 tokens.
- Ask which year had the most photos. Use a library with a busier year outside the most recent 12, plus videos, hidden photos and dates on both sides of midnight. Compare the answer to the visible photos for that viewer and time offset. Change a favorite and verify the next count.
- Check an explicit exposure such as 0.5 seconds, a camera model, and a month across a local time-zone boundary. Search for a sign with specific text. Verify the text does not also become a location filter.
- In a disposable profile with chat loaded, force the desktop process to exit. Verify the packaged model exits without reopening the app. Reopen it and check the previous reply. Repeat this check after a llama.cpp runtime change.
- Review two people with the same name, a group photo, a stack and a continuous camera burst. Confirm that Discover can include groups seen once. Merge a subset, verify unticked matches remain open, then test a rejection, a stale preview and Undo. Compare the People and Discover pages for an admin and a viewer limited to one folder.
- Switch to a viewer profile and reopen the tray. Check that the previous profile’s counts, QR code and admin controls are gone. Sign out while offline, reload and confirm that the library stays hidden until retry.
- Star more than 2,000 photos, navigate away during the save, and check the result in Favorites. Interrupt an upload after one batch and verify which files are confirmed, unconfirmed or unsent.
- Open two windows and a separate viewer with one shared folder. Star photos across two folders, then clear them. Verify each window updates its visible stars without reloading the unfiltered timeline. Delay the first live connection until an edit has landed. Confirm that retry catches up once.
- Upload two files with the same name and size that differ only in the middle. Retry each. Compare both stored copies with the sources. Disconnect after the server saves a batch and before the browser sees the receipt. Verify that Continue skips that batch and that retrying it preserves the files.
- Open the bundled offline map with one location. Confirm nearby place names, roads and the coastline are readable around a sample pin near San Francisco. Check **Fit All**, selection after manual zoom, and a group that spans several locations. Verify that no external font or tile request is made in offline mode.
- With one watched photo as the album and map cover, open Albums, Map and the place list in separate windows. Replace the photo and verify the visible pixels in all three windows, the selected place and the timeline. Use a viewer with a restricted folder list to check the fallback album cover. After a failed request, a new photo version should display without reopening the view.
- Open a map marker with Enter, tab to the photos, then press Escape. Focus should return to the marker or Fit All if the location left the viewport. Check the map credit, the photo strip and the controls on a phone in both orientations. Switch to Ask AI and confirm that the map renderer and its workers close.
- Interrupt a large album edit after a successful batch. Confirm the remaining selection and keep automatic restarts on hold through all batches. Open a large album, check all sort orders, then return to the album list and measure retained memory.
- Browse direct and streaming clips without pressing Play. Verify no conversions start. Start a streaming clip, switch photos before the playlist loads, and ensure retries stop. Reopen a clip, seek, retry after a failure and close the viewer. Check that playback stops and the player releases its media.
- Hold a preview request while switching photos. Try a failed preview, a full-resolution retry and two rapid zoom changes. Verify the full-size image is released after zooming out and hiding. In a slideshow, check keyboard focus, recovery from an offline drive and pause while hidden.
- Open Settings with a disconnected backup drive. The root page should load without waiting on the drive. Save a retention change, make a snapshot and verify its history. Disconnect and reconnect the test folder to check the missing and unavailable states.
- Change image search quality with an incomplete replacement index. The current search should remain available. Restore the missing media and check that switching completes only after the replacement vectors are readable.
- Open the same library in two tabs. Disconnect the browser, sign out in one tab and confirm the photo viewer closes in the other. Reconnect, reload and retry sign-out. Both tabs should return to the PIN screen. Sign in again in one tab and verify the other waits for **Open library**.
- In a separate browser profile with viewer access, open a photo. Remove that viewer’s folder access from the admin window. Verify the viewer returns to the changed-session screen, and reopening shows only the remaining shared folders.
- Use a disposable watched folder. Rename a starred photo and verify its entry and favorite stay together. Copy at least 160 files at once. Check that each path appears once when the scan finishes. Start the app with a previously registered drive disconnected and check that the catalog opens.

- On a group photo, check that low-quality unassigned detections appear under **Show possible faces**. Verify their thumbnails are requested only on expansion. Try Ignore, Undo and assigning a name. Verify named faces remain visible when collapsed and a viewer can inspect without editing.

## Check edits to watched files

- Use a disposable library. Edit just the middle of a photo, keeping its size and timestamp. Leave a second copy untouched. Check both the open viewer and a fresh window, at normal size and while zoomed. Compare the bytes of the downloaded original. Repeat with a movie and verify the next playback uses only the new frames.
- In the installed app, save two different originals with the same name twice in quick succession. Start with a file of that name already in Downloads. Check that the first file is unchanged and each of the four additional copies has the correct bytes. Repeat after cancelling one transfer.
- Close the app, change just the middle of a photo and preserve its size and timestamp. Reopen the app and choose **Refresh from disk** on the affected file in photo details. Check that the preview, zoomed photo and download agree. For an ordinary JPEG, verify that a second check keeps the same preview. Repeat with a file that cannot decode and confirm the previous preview remains available.
- Replace a photo that has camera and location tags with an untagged photo. Check the date and map. Set a manual date, position and rating, then replace the photo again and confirm the manual choices are still there.
- In a library upgraded from a previous release, change a large file that is in Trash. For an uncertain edit, check the Protected badge. Select protected items and restore them. Check that just those originals are rechecked and that the preview updates. Avoid testing deletion on personal files.
- After changing or evicting previews, compare the value in `cache_usage.total_bytes` with the sum of `lru_cache_entries.size_bytes`. Repeat after a failed edit or a rollback.

## Check RAW photos and video

- On a clean Mac, import a Canon CR3 in HDR PQ mode with the packaged helpers. Confirm the thumbnail appears before opening the photo, the preview uses the embedded image and a zoom request still reaches full resolution. Check both RAW and C-RAW. Compare preview and zoom colors. For a supported full-size camera render, expect `embedded_preview` at the full display dimensions when LibRaw is absent. If the camera provides only a small image, verify that the Mac still tries ImageIO.
- On Apple silicon, simulate a failed hardware encode in a disposable library. Open an HDR movie and a Live Photo with a MOV companion. Check that the retry uses software encoding, the HLS segment and MP4 proxy both contain H.264 video, and reopening uses the cached files. Also check normal playback, seeking and retry after an interrupted playlist.

- Use a JPEG and a RAW with distinct visible contents. Replace the RAW, rotate the JPEG, and check the cover, preview and zoom after each change. Use different aspect ratios. Check the dimensions beside the title, zoom near each edge and confirm that no part of the other photo is visible. Compare both Stacked Files downloads byte for byte. Move the JPEG out briefly, open the RAW, then return the JPEG. Its preview and face choices should return too.
- Upgrade a copy of a test library with standalone RAW files. Include a Canon HDR PQ capture, an Apple ProRAW with auxiliary images, a portrait shot and a Panasonic RW2 with a smaller embedded image. For the RW2 compare **Info** with the camera image area and the **RAW** size with the actual zoom image. Use **Refresh from disk** on each original. Check that the grid, People crops and viewer show the right photo and orientation. Verify the date, camera model, favorite, saved edits and original bytes after a second refresh and a restart.
- With two online watched folders, move a whole pair, then just one member of another pair. Check that each original opens and that moving a whole pair preserves the favorite. Upgrade a copy of a library where the two files were already in different watched folders. Both entries should open after the upgrade. Repeat with one drive offline, then reconnect it.

## Check exporting to a folder

- From the desktop app, export a Live Photo and a RAW pair to a test folder with a previous copy of just the still. Confirm the original remains intact and the new files in each pair share a suffix. Repeat two exports at once and check the file contents.
- Disconnect one source drive after selecting items. Verify the result reports how many files were copied and warns about incomplete items. A missing companion should leave no new file for that pair. An entirely unavailable selection must never report success.
- After the toast disappears, open **Server Status → Recent exports**. Check the count. Cancel the picker once, then retry to a separate destination. Only fully skipped items should be copied. Confirm that retry does not duplicate a successful or partially copied pair.
- During a large export, check that automatic restart waits for copying to finish. Briefly disconnect the live status connection, let the export finish, then reconnect. Check for one result in the initiating window. Repeat with a profile change and verify the old destination and result stay out of the new session.

## Check large libraries

Use a dedicated runner with several GB of free disk and memory. After building the web interface, run the following from the repository root.

```sh
cargo test -p truongphoto-server --release --locked --test soak_500k -- --ignored --nocapture
```

The test creates a temporary database and synthetic vectors. It does not need models or a photo library. Keep the reported times for ingest, index rebuild, timeline, map and filtered searches. Compare the initial map for an admin and a viewer restricted to one percent of the library. Check that two location pages return 200 distinct photos with the correct total. Check the first query after releasing the index, then compare 67 searches against exact results. Interrupt three replacement builds while running searches. Verify the active index stays usable and both recent and deleted entries keep the expected state after reopening. The concurrent test uses 16 readers and eight writers. It checks saved favorites and the totals used by Ask AI. The smaller 20,000-photo test runs in the regular suite.

To check duplicate handling separately, run this test in the same environment.

```sh
cargo test -p truongphoto-server --release --locked --lib synthetic_people_scale -- --ignored --nocapture
```

The synthetic review includes 24,000 profiles. It expects 100 matches and checks that 60 excluded pairs stay separate because of shared photos, different names or a previous dismissal. It then groups 12,000 synthetic face vectors and checks membership for all 2,000 groups. This checks the grouping code in isolation. Verify detection and recognition separately with sample photos.

## Before publishing

Summarize the changes for users in [desktop-update.md](desktop-update.md). The updater shows plain text, so keep each bullet short. A release uses the file only if its contents changed since the last tag. If it did not change, the workflow falls back to commit subjects.

Verify that the packaged app launches and that the bundled helpers and map work on each supported operating system. Confirm installer checksums, signed updater artifacts and an update from the last public version. Keep the build logs, versions and rollback result with the release record. Leave private paths, photo names and embeddings out of shared logs.
