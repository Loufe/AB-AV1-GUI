# Server libraries

A Linux server can offer input folders and separate output folders to a [remote controller](REMOTE.md). The controller needs neither a mounted share nor media tools. Standalone mode uses its native file picker.

## Set up the service

Choose a fresh, dedicated `CRFTY_DATA_DIR`. The first startup with library rules marks this data directory as server-only. Later starts require the rules, including before interrupted output recovery. Keep the `restricted-libraries` marker with your database backups. Standalone and `--headless` need a different data directory.

1. Create the source and destination directories. Give the service account permission to read the inputs and write to the outputs. Use separate trees for configuration, application data, temporary files and media.
2. Save `libraries.json` next to `server.json` in the server profile directory. Set its permissions with `chmod 600 libraries.json`. The profile size limit is 4096 bytes.
3. Start `crfty-cli --serve`. Restart the service after you edit the file. Removing a root also removes access to pending work under that root.

```json
{
  "inputs": { "Films": "/srv/films" },
  "outputs": { "Converted": "/srv/done" }
}
```

Keys are labels the controller sees. Values must name existing absolute Linux directories. Roots must be disjoint. Avoid symlinks and separate mounts of the same filesystem. Mount each media volume at its chosen root or above it. The browser cannot cross nested mounts. Without a library configuration, a fresh service can control an existing local queue but offers no folders.

## Choose what to queue

Browse one directory at a time. Input listings use the server's scan extensions. Output listings show directories. Selecting an individual file writes directly under the chosen destination. Selecting a folder preserves the tree below it. For example, adding `Films/Shows` puts `Shows/One/Episode.mp4` at `Converted/One/Episode.mkv`. Existing outputs are skipped even when the server settings allow overwrite.

If an entry disappears or the server cannot inspect it, the browser lists the other entries and shows a skipped count for the whole directory. Changing pages lists the directory again. The count can change as files move. A file may be visible by name even when the service cannot read its contents.

Adding a folder checks its contents again, including subfolders. The add summary lists unavailable entries on their own skipped line. An inaccessible subfolder counts once because the server cannot count the files inside. Check permissions and retry after restoring access. The server still rejects an unavailable selection or an invalid destination.

Each selection refers to a server object. The server retains up to 4096 references. If a reference expires or the server restarts, choose the item again. The queue stores native paths. A name such as `episode:1?.mp4` works even from Windows. A name containing invalid UTF-8 can appear in a listing but the journal cannot store it. The add result counts these skips separately.

## Storage and trust requirements

Use a dedicated, unprivileged service account. Restrict its filesystem and network access at the operating system level. Supply only trusted media. A media tool can interpret embedded references and open other resources with the service account's permissions. Library rules govern the paths CRFty supplies to the tools. They do not sandbox a decoder.

Keep output trees, their ancestors and the service's temporary storage under trusted control. Give the service exclusive write access to output trees. Do not move active directories or modify staging files while it runs. Ownership checks and a subsequent rename or unlink are separate operations. A competing writer can change a name between them.

The server uses [rustix](https://docs.rs/rustix/1.1.6/rustix/fs/fn.openat2.html) for [directory-relative opens](https://man7.org/linux/man-pages/man2/openat2.2.html). It checks root and mount identity, rejects symlink traversal and excludes files with multiple hard links. A mount ID from `statx` is required. Use Linux 5.8 or later and an output filesystem that supports atomic `RENAME_NOREPLACE`. A failed publication leaves the existing destination alone.

The coordinator pins open files through a run. Media children must be able to reopen the coordinator's [file descriptors through procfs](https://man7.org/linux/man-pages/man5/proc_pid_fd.5.html). Private temporary aliases give extension-sensitive tools a container name. The queue and History keep the native identity. A later source check still verifies the original name.
