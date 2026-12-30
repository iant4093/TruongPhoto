# Managing local AI and reviewing People

Open **Settings → Local AI & Models → AI resources** as an admin. These settings are saved on the server and affect everyone connected to it.

## Managing memory

| Goal | What to do | What to expect |
| --- | --- | --- |
| Keep AI out of the way during a game | Select **Gaming** in Settings, Ask AI, Server Status, or the desktop tray. | Active chat stops and model memory is released. New messages use Basic search. Background analysis, automatic merges and new semantic inference pause. An operation already in progress may finish. |
| Release memory once | Choose **Unload AI**. | An active chat, including another user's, stops. A future message or indexing job can load models again. |
| Keep normal chat but free memory quickly | Choose **Balanced** and set **Release idle chat** to **After each reply** or **30 seconds**. | The next message can take longer while the model starts. The idle check runs every two seconds. |
| Stop your current question | Use **Stop** while waiting for an answer. | The stop request targets your current turn. A response already committed to history can still appear when you reopen the conversation. |
| Resume after playing | Choose **Exit gaming** or **Balanced**. | Regular chat and analysis become available. A separate manual pause on indexing stays in effect. |

Gaming keeps ordinary browsing, metadata filters and searches of previously indexed text available. Visual similarity searches and automatic update restarts wait until Gaming ends. Scanning folders, generating thumbnails, backups and manual cleanup can still use CPU or disk. Quit from the tray to stop the desktop server entirely.

In Server Status, **Server + chat RAM** includes the local server and the chat model process. **Chat RAM** is the chat process alone. The browser or desktop window uses additional memory for the interface and previews. **Available RAM** is measured across your computer. GPU 0 usage includes other apps.

## What loads and when

Closing to the tray stops AI status polling, preview preloading and slideshow playback until the window returns. Opening Ask AI checks model status. The conversation list loads the newest 50 titles when visible. On a phone, tap **Show conversations** to load it. Use **Earlier conversations** for more. If history is unavailable, choose **Retry conversations**. A slow history request times out after 15 seconds. This limit does not apply to generating a reply. Selecting a past conversation fetches the newest 20 messages and up to eight preview results per reply. Use **Earlier messages** or **Show all results** to see more. A new question uses a six-message history window and saved filters. There is one active chat slot for the server.

Ask AI keeps up to eight unsent drafts in the current window. Each stays with its conversation when you switch pages. A failed or stopped question stays editable. Desktop updates wait for unsent drafts. Send them, erase the text or use **Discard drafts** in Conversations. Signing out or closing the app completely clears them.

On Windows, **Switch to Gaming automatically** is optional. It checks for full-screen Direct3D games every five seconds. Add executable names such as `game.exe` for borderless games or other foreground apps. Automatic resume waits for three consecutive checks outside the game. A manual Gaming selection stays in effect until you change it.

Balanced is the default. Short requests for dates, favorites, media types, named people, face counts, orientation, exact camera settings, named places and newest or oldest photos can use library filters without loading the chat model. Try “Show my photos from the last two weeks” followed by “Only show favorites”. A request with a visual subject can still use the image search model. Choose Maximum to send simple requests through your selected chat model as well.

To find a word on a sign, try `Find photos with the text "OPEN"`. This searches text already recognized in your photos. Quotation marks keep names and dates inside the text you want to find. Adding a subject such as “beach signs” can also start a visual search.

In Balanced mode, “Show me my best photos” starts with favorites and ratings, so it can skip the text model. “Which camera do I use the most?”, “Who is in my photos?” and “Which folders are in my library?” also use saved data. A person’s count is the number of distinct visible items featuring them. Adding a specific scene or restriction can require the chat model.

Ask “How many photos and videos do I have?” or “Which year had the most photos?” for a count across your visible folders. These questions leave the conversation’s search filters in place. Counts exclude hidden photos and Trash. Each live photo, motion photo or paired RAW and JPEG counts as one photo. A tie for the busiest year or month shows the most recent winner. The calendar uses the time offset sent by your device.

In **Ask AI**, use names you’ve assigned in **People**. “Show photos of Morgan and Chris” looks for both people together. “Show photos of Morgan or Chris” looks for either person, including photos of both. Try “Show photos of Morgan without Chris”, then “Only the vertical ones”. If two people share a first name, choose the right portrait or enter the full name. The same choice works when excluding someone. “Show photos with at least three people” uses the number of detected faces. Recognition can miss a face, so check the photos before sharing.

You can also search by portrait without naming anyone. Open **Filters → Choose people** in the search results. Select a portrait to include it, or use **Exclude** to leave that person out. With two or more people included, choose **Match all** for a group photo or **Match any** for photos of at least one of them. Selections stay in place while you search for another name. Use **Selected** to review the list, then **Apply**. **Cancel** or Escape discards changes in the picker.

Local chat starts on the first question that needs it and normally unloads after one idle minute. Hiding the desktop window releases idle models by default. If a reply is underway, it finishes and saves normally. The next idle check, usually within two seconds, releases the model unless a new conversation turn has started. Leaving Ask AI or hiding its browser tab shortens the chat timeout to at most 30 seconds. Sending another message restores your configured timeout. In Balanced mode, the text encoder and image search index follow the same timeout if Ask AI used them last. A more recent search keeps its resources. **Free analysis memory when idle** controls separate photo analysis sessions and search indexes.

Removing a filter or selecting **Clear filters** does not start a chat model. The filter bar above the prompt shows what is active. Labels in earlier replies describe those results. Removing one filter keeps other filters and any people you selected by name. If a subject remains in the search, the image search model may still be needed.

People can show saved profile photos and match suggestions without opening the full face search index. Opening a named profile checks examples for at most 24 potential matches. This optional check pauses while chat is busy, in Gaming mode or under memory pressure in Balanced mode. Small imports can find similar unassigned faces directly in the saved vectors. Large grouping jobs can load an index. Gaming, Unload AI and the desktop hide setting can release idle search indexes without deleting saved results. If a chat interrupts a background search index rebuild, the worker waits at least one minute before retrying that rebuild. This delay does not apply to processing new photos.

Download sizes show disk space for the model files. Actual memory use also depends on context length, GPU layers and the selected features. When you request a download, TruongPhoto verifies managed model files against the published checksums. If a transfer stops, retry the download. A complete, verified file can be reused even if it was still named `.part`. Opening Ask AI does not run this check.

- Start with a limit of four chat CPU threads and 8,192 tokens of text context. Balanced caps chat inference at one fewer than the available logical CPUs, with at least one thread. Maximum uses the selected thread count. For a new photo search in Fast, Smart or any CPU-only tier, Balanced asks for the filters and lets the library describe its results. For longer CPU-only conversations at 8,192 tokens or more, Balanced shortens the instructions while keeping the same library summary and recent conversation history. The default requests all available GPU layers. On the first model request, Balanced checks whether the bundled Windows runtime lists any GPU devices. If it reports none, the app uses the CPU limits and shows **Ready · CPU** without changing your saved settings. Choose **Unload AI** to refresh this check on the next model request. Fewer layers move work toward CPU and system RAM. Choose a smaller tier or shorter context if memory is tight.
- If the local chat model fails to start or its request times out, TruongPhoto stops the failed process. In Balanced mode the status shows how long the model is paused. Questions use Basic for one minute. The model can start again on your next question after that. Changing the chat configuration or choosing **Unload AI** lets you retry sooner. On Tier 2+ and Tier 3, a GPU failure in Balanced mode falls back to Basic to avoid loading the large model a second time on the CPU. Set GPU layers to zero to request CPU-only chat.
- **Double-check Ask AI results by looking at photos** is optional on Smarter and Best. The check starts only for relevant requests with at least two usable thumbnails and enough free memory. It needs at least 16,384 tokens of context. Balanced checks up to four thumbnails on CPU, or fewer with a low thread limit. GPU mode and Maximum can compare up to ten. The other results remain available. Balanced unloads the image model when the review finishes.
- While **Checking photos** is visible, choose **Show results now** to skip that comparison and keep the original search. **Stop** cancels the whole request. A completed comparison shows **Photos checked**. If you prefer to skip every check, turn off the option in **Local AI & Models**.
- **Server + chat** already includes **Chat RAM**. GPU 0 figures, where available on Windows with NVIDIA drivers, cover the entire device. They include games and other applications. Missing counters leave a RAM-only estimate.
- Balanced can temporarily use Basic search for low memory or an estimated cold start that would leave too little free memory. **Maximum** relaxes those checks and allows more work in parallel. Neither setting guarantees a specific memory limit. The automatic reserve is 10% of RAM, clamped to 1–4 GiB, plus 512 MiB of GPU memory. If a smaller configuration for the selected model is estimated to fit, Ask AI and Settings offer admins a shortcut to use 4,096 tokens and, if necessary, fewer GPU layers. The shortcut saves those settings for everyone on the server, keeping the selected model and reserves. While someone is chatting, finish or stop the reply before changing the model’s memory settings.
- **Reduce chat RAM with direct loading** is on by default on Windows. Balanced can use direct reads on Smarter and Best with eight or more GPU layers. For the bundled Smarter model (12B) running entirely on the CPU, it can use buffered reads to load the weights once. Both methods need additional memory that Windows can commit. Startup time depends on your storage. If Windows has too little commit space or you disable this option, the app uses standard loading. Balanced avoids repacking large memory-mapped models to reduce peak RAM use. In the bundled runtime, Balanced skips a warm-up pass, lets idle CPU workers sleep, and limits the chat server’s prompt cache to 128 MiB unless you configured your own cache limit.
- **Photo analysis progress** shows separate results for image search, faces and text. A successful pass with no faces or no text still counts as completed. Older records without that information update on a future pass. A queued repair stays pending until its engine succeeds.
- When two people share a name, select the correct profile in chat. **Open in Search** uses the selected profile. Search loads more results on demand. A `+` on a result count indicates a partial ranking. Narrow the filters if you reach the candidate limit or refresh if a ranked search has been idle for 10 minutes.

## Reducing duplicate people

**People** shows named and pinned profiles and groups with at least six independent appearances. A stacked photo, copies of the same file and a continuous burst from the same camera each count once. Each card shows the full face count.

**Discover** starts with smaller unnamed groups seen on two to five occasions. To review someone seen only once, select **Include groups from just one photo or burst**. Naming or pinning someone brings them into People. All matching photos remain available when you open the profile. Admins can review hidden profiles under **More people options → Show hidden people**.

A new automatic profile needs three independent sightings by default. A stack counts once. A matching primary file fingerprint connects copies even across stacks or folders. A viewer’s People page counts only photos in their allowed folders. Consecutive shots less than three seconds apart on the same camera count together. The fingerprint uses the file size and samples from the beginning and end of each file. It only limits how much evidence repeated photos contribute. Your files and existing face assignments stay in place. The same rule applies to examples and votes in duplicate review. The strongest face from each stack or burst contributes to the initial profile average. Other matched photos still appear under that person. Raise **Sightings to create a person** to require more evidence. This changes future grouping. It leaves existing profiles intact.

When you open a person, you see one matching photo per stack. If the usual stack cover does not show them, TruongPhoto picks a version that does. **Show all matching versions** expands the list to include other versions showing that person. The stack badge counts all accessible versions in the stack. Moving a photo to Trash from the profile grid affects only the selected photo. The other versions stay in your library.

**Face matching** defaults to Conservative. Balanced and Aggressive allow closer calls when adding a face or suggesting a repair. Automatic high-confidence merges are **off by default**. Enabling them allows the server to merge eligible groups in the background. Profiles that appear together in one photo, have conflicting names or were marked different stay separate during automatic merging. Even hidden photos and photos in Trash can rule out a merge if both people appear together. Automatic merging also skips profiles assigned more than once in a single photo. If both profiles have been named or pinned, they need a manual decision even when their names match. Named and pinned suggestions start unticked.

1. In **People → Check repeated assignments in one photo**, compare the faces and inspect the photo. Unassign only a face that belongs to someone else. Mirrors, screens and collages can show the same person more than once.
2. Use **People → Review → Compare one pair at a time**. Compare example faces. **Same person** merges the profiles. **Different people** saves a lasting decision. **Skip for now** leaves them undecided. Each profile appears on one card at a time. Merging ticked groups leaves the other matches undecided unless you check the option to mark them as different. **None are the same** marks every match on that card as different from its main profile. **Merge all ticked** applies only to the cards displayed in this round. Cards behind **Show more** and unticked groups stay available for later. Open **Compare more photos** to match each numbered group to its portrait and examples.
3. In **People → Repair existing groups**, choose **Preview changes**. The preview uses saved face data and shows up to 12 groups at a time. Each group keeps the portrait marked **Keep**. Select a portrait to compare sample photos. **Skip** leaves out the whole group for this repair. **Show more groups** adds the next batch without bringing back skipped groups. **Apply** merges only the groups displayed in this preview. You can preview the rest later. If the preview is empty, select **Review possible matches**. Conservative repair requires at least four independent matches for the smaller group. Balanced and Aggressive need at least three. The separate setting for creating new groups does not lower these limits. If a selected profile changes before you apply a preview, refresh People and review it again.
4. In the photo inspector, choose **Show 1 possible face** (or the number shown) to review small, blurry or turned faces separately. A weak detection can still be a real person. Assigned faces and manual corrections stay visible. You can move a face, create a person, choose a cover, remove a wrong assignment, or ignore a false detection. When a name already exists, check the suggested profile first. People and Ask AI recognize accents entered with different keyboard layouts and ignore extra spaces. Two people can still share a name. A matching hidden profile triggers a notice in the editor.
5. When renaming a profile to a shared name, choose the matching portrait and **Merge into selected**, or use **Keep separate** to save the name without joining profiles. A hidden target stays hidden. **Cancel** leaves both profiles unchanged.
6. For a manual merge, choose **Merge people** at the top of People or under **More people options** on smaller screens. Use **Find people** to select profiles across several name searches. Choose the portrait to keep, then **Merge Selected**. If the profiles have different names, review the resulting name before you confirm. If another device has already changed an assignment, review the refreshed faces before trying again.
7. **Undo** restores the latest eligible People edit across the whole server. History keeps up to 20 edits. A repair batch or **Merge all ticked** counts as one edit. Later changes to the affected profiles can block undo. **Skip stale edit** discards only that undo entry. Restored identities stay separate during future automatic merges.

Use **More people options → Run face clustering** to reconsider unassigned detections after changing the sightings threshold. It uses existing data. Gaming mode and active chat take priority. If someone edits People during grouping, the app discards stale proposals. Background grouping can retry later.

## Searching and sharing a library

Open **Filters** in Search to narrow the results. **Metadata** uses the information saved with your photos. **OCR** searches text indexed from images. The person picker loads when the filter panel opens. Each applied filter has a remove button, including filters carried over from Ask AI. **Clear filters** keeps the search text. **Clear Search** leaves search.

A photo copied into a watched folder can take a moment to appear. Large batches trigger an incremental scan. You can browse the existing catalog while the desktop checks connected drives. If a drive is unavailable, reconnect it and use **Check & Scan** to refresh the folder.

If a preview or the original photo is unavailable, check its drive or network connection and use **Retry preview** or **Retry full resolution**. Zooming back out keeps the original briefly. After eight seconds at normal zoom, the viewer releases the full-size image when its preview is available. A slideshow skips an unavailable photo while playing and pauses after repeated failures. Use **Retry photo** or move to another photo.

When adding or removing thousands of photos, TruongPhoto updates the album in batches. If a later batch fails, the unconfirmed items stay selected. Refresh the album to see which changes arrived before retrying. Removing a photo from an album leaves it in the library.

Browser tabs at the same address share a sign-in. With browser storage enabled, signing out hides the library in those tabs, including when the server is offline. If you see **Sign-out not confirmed**, reconnect and choose **Retry sign-out** before leaving the device. Closing a tab alone does not end a session. After a different person signs in, existing tabs ask before opening the current library.

A saved favorite updates other connected views of the same library. Each account receives changes only for photos it can see. The Timeline can update stars directly. A filtered Favorites list may need to load a new page when a photo joins it. **Connecting…** means live updates are pending. Photos can already be visible. The library catches up when the connection recovers.

## Browsing Memories

Use the year buttons to switch reviews. With a year focused, press an arrow key to move to the next or previous choice. Home selects the newest year and End selects the oldest. The profile and theme pickers use the same keys.

Month totals include photos and videos, using the recorded time zone when available. A trip that crosses New Year belongs to the year it began. The list below the review includes trips from every year. **Show more trips** adds another set. Opening a trip and returning to Memories keeps your place. If the review or trip list fails to load, **Retry** refreshes that section.

## Retrying uploads

After an interrupted upload, **Continue** sends only files that have not been submitted. Choose **Show files to check** to see or copy the affected filenames before closing the window. Check the Timeline for unconfirmed items before retrying them. When the same filename arrives again in the same upload folder and month, TruongPhoto checks the full contents before reusing a photo. An edited copy gets a different filename. If a previous copy is in Trash, uploading again keeps the new copy separate.

If a file finishes copying but the library cannot index it, the completed file stays in its destination. Retry with the same filename or rescan the folder. Keep the original until you can open the saved copy.

**Earlier uploads** could miss edits when the new file had the same name, size, beginning and end as the existing copy. Compare those uploads with your originals before deleting a source copy. Upload any missing version again after updating.

## Exporting originals to a folder

As an administrator in the desktop app, select up to 20,000 items and choose **Export**. Pick a folder outside the library. Watch progress in the activity panel. When a filename already exists, the app adds a number to the new copy. Matching parts of a Live Photo or RAW pair use the same number.

Export keeps the source files intact. If a companion is missing, the app skips that pair and reports an incomplete export. Other selected items can still finish. Open **Server Status → Recent exports** for the last five results in this window. Check the drives and destination before retrying. If available, **Retry skipped items** asks for a folder and sends only items that wrote no files. If part of a pair was copied, check it separately. Repeating the entire selection can create duplicates.

Results disappear when you sign out or reload. If the server restarts before confirming an export, check the destination contents. TruongPhoto never repeats the copy automatically.

## RAW and JPEG pairs

When a photo has both a RAW and a JPEG or HEIC, the thumbnail, preview, ordinary zoom and face analysis use the companion image. Select **RAW 100%** to inspect the RAW. Open **Info → Stacked Files** to download a specific file. The main download button still saves the primary original.

When a companion joins a previously indexed RAW, the app replaces the preview and checks faces again. An edit to the RAW alone preserves the companion’s face assignments while it is available.

## Edits in watched folders

Saving changes to a photo refreshes its preview and queues fresh analysis. Reopening the full photo, downloading it or restarting a video checks for an updated version. If a new file has no camera details, GPS coordinates or embedded video, TruongPhoto clears the old file’s details. Your title, rating, favorite and manually set date and location stay with the library entry. An open timeline can pick up individual saves without a reload. If the photo has moved, the app tries to keep its favorites, albums and face assignments.

A routine scan skips files whose size and modification time match the library. When your computer reports an individual write, TruongPhoto checks it even if those values stayed the same. It compares all bytes of newly indexed files up to 32 MiB. For larger files it checks the size, time and the first and last 64 KiB. Older entries gain the full comparison as files change. The upgrade does not reread every photo.

If an editor keeps the size and time unchanged and the app missed the write, a scan can miss the edit. As an administrator, open the photo’s details, find the original in **Stacked Files** and choose **Refresh from disk** beside that file. A confirmed match keeps its existing preview and faces. A changed file or one without enough information for a full comparison gets a new preview and metadata. Check face assignments again after indexing. Your original, albums, favorites and saved edits stay intact. Only the selected file is checked. To keep both versions, save the edit under a new name.

Before emptying Trash, check the original folder for files saved over old names, especially ones edited before this update. Older entries might still have the previous photo’s date or location. Check those details before sharing.

## Emptying Trash

Recently deleted items normally stay in Trash for 30 days. Restore an item there before cleanup to bring it back into the library. If you choose **Remove from Trash** or **Empty Trash**, read the confirmation first. It groups items by what will happen to the originals.

- In folders where disk deletion is off, cleanup leaves the originals on disk and hides the items from the library.
- With disk deletion enabled, cleanup moves originals to the system Trash or Recycle Bin. It can skip changed files and offline folders. Check the result before retrying.
- **Protected** means a file may have changed and the app can’t confirm it matches the old copy. Cleanup skips it. In **Clean up → Recently deleted**, choose **Select protected**, review the selection and choose **Restore**. The app checks those files again. If the drive was offline, reconnect it and rescan its folder.
- **Cleanup pending** means some files may already have moved. Check the system Trash or Recycle Bin and the original folder. TruongPhoto can’t restore these items from its own Trash.

## Backups and updates

Automatic update restarts wait while Gaming is on or the server is busy with work such as an active answer, a model download, a backup or Trash cleanup.

Keep a backup of your current library before upgrading. Pending database migrations commit together. If a step fails, the app rolls back the upgrade. If the database came from an unfamiliar version, use the version that last updated it or a compatible newer release. Database migrations 19–21 handle existing installations, including the earlier version 18 schema, then add review history, analysis tracking and fast library counts. Migration 22 adds file comparisons and a flag for protected originals. Migration 23 counts the current preview and video cache once, then tracks its size as files change. Migration 24 repairs RAW and Live Photo pairs whose files ended up in different watched folders. It uses the recorded paths and leaves the originals where they are. If both files move together, TruongPhoto tries to keep them paired. If only one moves to another watched folder, the JPEG, HEIC or Live Photo still keeps the favorite, albums and person assignments. The RAW or movie appears in its own folder once the drive is available. Check both entries before emptying Trash.

Under **Settings → Show Advanced Storage, Backups & Performance Settings → Storage & Backups**, enable **Include face and image-search data** to include analysis in manual and scheduled snapshots. It defaults to off. A paired backup waits for analysis and vector cleanup so the database and analysis files can be copied together. Each paired snapshot can require several extra GB. Protect the database and the analysis files as private data, and keep a separate backup of original photos and videos.

Save any changes to the backup directory or **Keep Backups** before choosing **Back Up Library Now**. Backup history loads when you open the advanced settings. A missing directory can be normal before the first backup. If you already have snapshots, check the drive and choose **Refresh backup history** or **Retry backup history** before making another backup.

Rolling backups use names such as `library-20261201-120000-000.db`. Store archival copies outside the rolling backup directory. When listing a new paired backup, the app checks that the expected analysis files are present and match the sizes recorded at backup time. A missing or shortened file causes that snapshot to appear as database-only. Size checks cannot detect every kind of corruption.

For a paired restore, quit TruongPhoto completely. Find the directory that contains the active `library.db`. In the shared layout this is the `data` subfolder of your TruongPhoto storage folder. Older libraries can have `library.db` directly in the storage folder. Keep a separate copy of the current data directory. Move the existing `library.db`, its `-wal` and `-shm` files if present, and the `vectors` folder aside. Copy the database snapshot into the data directory as `library.db` and its matching `.vectors` directory as `vectors`. Keep the two parts from the same snapshot. Derived search indexes can be rebuilt from the saved vector files. The snapshot does not include model downloads, executables or original media.

After a database-only restore, open **AI resources → Library health**. The check reads the active image and face vectors, online assets and thumbnail files without starting a model. Thumbnail checks run in small batches outside the database reader. An inaccessible thumbnail drive or unreadable file is reported separately and skipped. **Queue repairs** retries failures, recreates missing thumbnails and schedules affected analysis. It preserves original media and People assignments. Face recovery depends on the detector finding the face again. Empty profiles stay available for review. A manually paused library stays paused.

If the vector files are valid but a derived search graph is missing, large indexes rebuild from saved vectors as background work resumes. A damaged or truncated vector file may require restoring the corresponding backup first.
