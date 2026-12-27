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

## What loads and when

Closing to the tray stops AI status polling, preview preloading and slideshow playback until the window returns. Opening Ask AI fetches status and the newest 50 conversation titles. Use **Earlier conversations** for more. Selecting a past conversation fetches the newest 20 messages and up to eight preview results per reply. Use **Earlier messages** or **Show all results** to see more. A new question uses a six-message history window and saved filters. There is one active chat slot for the server.

Ask AI keeps up to eight unsent drafts in the current window. Each stays with its conversation when you switch pages. A failed or stopped question stays editable. Desktop updates wait for unsent drafts. Send them, erase the text or use **Discard drafts** in Conversations. Signing out or closing the app completely clears them.

On Windows, **Switch to Gaming automatically** is optional. It checks for full-screen Direct3D games every five seconds. Add executable names such as `game.exe` for borderless games or other foreground apps. Automatic resume waits for three consecutive checks outside the game. A manual Gaming selection stays in effect until you change it.

Balanced is the default. Local chat starts on the first question that needs it and normally unloads after one idle minute. Hiding the desktop window releases idle models by default. Leaving Ask AI or hiding its browser tab shortens the chat timeout to at most 30 seconds. Sending another message restores your configured timeout. An active answer keeps its slot. In Balanced mode, the text encoder and image search index follow the same timeout if Ask AI used them last. A more recent search keeps its resources. **Free analysis memory when idle** controls separate photo analysis sessions and search indexes.

People can show saved profile photos and match suggestions without opening the full face search index. Opening a named profile checks examples for at most 24 potential matches. This optional check pauses while chat is busy, in Gaming mode or under memory pressure in Balanced mode. Small imports can find similar unassigned faces directly in the saved vectors. Large grouping jobs can load an index. Gaming, Unload AI and the desktop hide setting can release idle search indexes without deleting saved results.

Download sizes show disk space for the model files. Actual memory use also depends on context length, GPU layers and the selected features. When you request a download, TruongPhoto verifies managed model files against the published checksums. If a transfer stops, retry the download. A complete, verified file can be reused even if it was still named `.part`. Opening Ask AI does not run this check.

- Start with a limit of four chat CPU threads and 8,192 tokens of text context. Balanced caps chat inference at one fewer than the available logical CPUs, with at least one thread. Maximum uses the selected thread count. The default requests all available GPU layers. Fewer layers move work toward CPU and system RAM. Choose a smaller tier or shorter context if memory is tight.
- If the local chat model fails to start or its request times out, TruongPhoto stops the failed process. In Balanced mode the status shows how long the model is paused. Questions use Basic for one minute. The model can start again on your next question after that. Changing the chat configuration or choosing **Unload AI** lets you retry sooner. On Tier 2+ and Tier 3, a GPU failure in Balanced mode falls back to Basic to avoid loading the large model a second time on the CPU. Set GPU layers to zero to request CPU-only chat.
- Visual double-check is optional on Tier 2+ and Tier 3. It requires at least 16,384 tokens and can inspect up to ten thumbnails. Text routing starts without loading the image projector. A visual pass only starts with usable thumbnails and enough headroom. Balanced releases that larger process after the pass. Turning off the visual option avoids the second start.
- **Server + chat** already includes **Chat RAM**. GPU 0 figures, where available on Windows with NVIDIA drivers, cover the entire device. They include games and other applications. Missing counters leave a RAM-only estimate.
- Balanced can temporarily use Basic search for low memory or an estimated cold start that would leave too little free memory. **Maximum** relaxes those checks and allows more work in parallel. Neither setting guarantees a specific memory limit. The automatic reserve is 10% of RAM, clamped to 1–4 GiB, plus 512 MiB of GPU memory. If a smaller configuration for the selected model is estimated to fit, Ask AI and Settings offer admins a shortcut to use 4,096 tokens and, if necessary, fewer GPU layers. The shortcut saves those settings for everyone on the server, keeping the selected model and reserves. While someone is chatting, finish or stop the reply before changing the model’s memory settings.
- **Reduce chat RAM with direct loading** is on by default on Windows. Balanced can use it on Tier 2+ and Tier 3 with eight or more GPU layers. It can reduce resident RAM after a prompt but needs additional committed memory from Windows. Starting a model may take longer on a slow disk. The app checks the current commit limit first and retries with normal loading if direct I/O fails. Disable it to return to standard loading. In the bundled runtime, Balanced skips a warm-up pass, lets idle CPU workers sleep, and limits the chat server’s prompt cache to 128 MiB unless you configured your own cache limit.
- **Photo analysis progress** shows separate results for image search, faces and text. A successful pass with no faces or no text still counts as completed. Older records without that information update on a future pass. A queued repair stays pending until its engine succeeds.
- When two people share a name, select the correct profile in chat. **Open in Search** uses the selected profile. Search loads more results on demand. A `+` on a result count indicates a partial ranking. Narrow the filters if you reach the candidate limit or refresh if a ranked search has been idle for 10 minutes.

## Reducing duplicate people

**People** normally shows named or pinned profiles and groups in at least six distinct photos or stacks. Each stack counts once. Repeated detections in one photo and unstacked copies with the same primary file fingerprint also count once. Cards still display the total face count. **Discover** shows smaller unnamed groups from more than one photo or stack. Select **Include groups from just one photo** to also see profiles based on a single photo or stack. Naming or pinning one brings it into People. These filters preserve the underlying profiles. Admins can inspect **Hidden** separately.

A new automatic profile needs three independent sightings by default. A stack counts once, as do unstacked copies with the same primary file fingerprint. Consecutive shots less than three seconds apart on the same camera count together. The fingerprint uses the file size and samples from the beginning and end of each file. It only limits how much evidence repeated photos contribute. Your files and existing face assignments stay in place. The same rule applies to examples and votes in duplicate review. The strongest face from each stack or burst contributes to the initial profile average. Other matched photos still appear under that person. Raise **Sightings to create a person** to require more evidence. This changes future grouping. It leaves existing profiles intact.

**Face matching** defaults to Conservative. Balanced and Aggressive allow closer calls when adding a face or suggesting a repair. Automatic high-confidence merges are **off by default**. Enabling them allows the server to merge eligible groups in the background. Profiles that appear together in one photo, have conflicting names or were marked different stay separate during automatic merging. Automatic merging also skips profiles assigned more than once in a single visible photo. If both profiles have been named or pinned, they need a manual decision even when their names match. Named and pinned suggestions start unticked.

1. In **People → Check repeated assignments in one photo**, compare the faces and inspect the photo. Unassign only a face that belongs to someone else. Mirrors, screens and collages can show the same person more than once.
2. Use **People → Review → Compare one pair at a time**. Compare example faces. **Same person** merges the profiles. **Different people** saves a lasting decision. **Skip for now** leaves them undecided. For larger batches, saving an individual card treats unticked people as different. **Merge all ticked** leaves unticked groups for later.
3. In **People → Repair existing groups**, choose **Preview changes**. Compare the samples, skip uncertain groups and apply only the remaining proposals. This uses existing vectors. A preview can be empty even when there are less certain matches in Review.
4. In the photo inspector, move a face, create a person, choose a cover, remove a wrong assignment, or ignore a false detection. When a name already exists, check the suggested profile first.
5. When renaming a profile to a shared name, choose the matching portrait and **Merge into selected**, or use **Keep separate** to save the name without joining profiles. A hidden target stays hidden. **Cancel** leaves both profiles unchanged.
6. **Undo** restores the latest eligible People edit across the whole server. History keeps up to 20 edits. A repair batch or **Merge all ticked** counts as one edit. Later changes to the affected profiles can block undo. **Skip stale edit** discards only that undo entry. Restored identities stay separate during future automatic merges.

Use **More people options → Run face clustering** to reconsider unassigned detections after changing the sightings threshold. It uses existing data. Gaming mode and active chat take priority. If someone edits People during grouping, the app discards stale proposals. Background grouping can retry later.

## Emptying Trash

Recently deleted items normally stay in Trash for 30 days. Restore an item there before cleanup to bring it back into the library. If you choose **Remove from Trash** or **Empty Trash**, read the confirmation first. It groups items by what will happen to the originals.

- In folders where disk deletion is off, cleanup leaves the originals on disk and hides the items from the library.
- With disk deletion enabled, cleanup moves originals to the system Trash or Recycle Bin. It can skip changed files and offline folders. Check the result before retrying.
- **Cleanup pending** means some files may already have moved. Check the system Trash or Recycle Bin and the original folder. TruongPhoto can’t restore these items from its own Trash.

## Backups and updates

Automatic update restarts wait while Gaming is on or the server is busy with work such as an active answer, a model download, a backup or Trash cleanup.

Keep a backup of your current library before upgrading. Pending database migrations commit together. If a step fails, the app rolls back the upgrade. If the database came from an unfamiliar version, use the version that last updated it or a compatible newer release. Database migrations 19–21 handle existing installations, including the earlier version 18 schema, then add review history, analysis tracking and fast library counts. The application leaves original media in its watched folders.

Under **Settings → Show Advanced Storage, Backups & Performance Settings → Storage & Backups**, enable **Include face and image-search data** to include analysis in manual and scheduled snapshots. It defaults to off. A paired backup waits for analysis and vector cleanup so the database and analysis files can be copied together. Each paired snapshot can require several extra GB. Protect the database and the analysis files as private data, and keep a separate backup of original photos and videos.

Rolling backups use names such as `library-20261201-120000-000.db`. Store archival copies outside the rolling backup directory. When listing a new paired backup, the app checks that the expected analysis files are present and match the sizes recorded at backup time. A missing or shortened file causes that snapshot to appear as database-only. Size checks cannot detect every kind of corruption.

For a paired restore, quit TruongPhoto completely. Find the directory that contains the active `library.db`. In the shared layout this is the `data` subfolder of your TruongPhoto storage folder. Older libraries can have `library.db` directly in the storage folder. Keep a separate copy of the current data directory. Move the existing `library.db`, its `-wal` and `-shm` files if present, and the `vectors` folder aside. Copy the database snapshot into the data directory as `library.db` and its matching `.vectors` directory as `vectors`. Keep the two parts from the same snapshot. Derived search indexes can be rebuilt from the saved vector files. The snapshot does not include model downloads, executables or original media.

After a database-only restore, open **AI resources → Library health**. The check reads the active image and face vectors, online assets and thumbnail files without starting a model. Thumbnail checks run in small batches outside the database reader. An inaccessible thumbnail drive or unreadable file is reported separately and skipped. **Queue repairs** retries failures, recreates missing thumbnails and schedules affected analysis. It preserves original media and People assignments. Face recovery depends on the detector finding the face again. Empty profiles stay available for review. A manually paused library stays paused.

If the vector files are valid but a derived search graph is missing, large indexes rebuild from saved vectors as background work resumes. A damaged or truncated vector file may require restoring the corresponding backup first.
