# Release hardware checklist

Run before each release, on real Sonos speakers and an iPhone with the App, against a Bridge running the release's image as described in the [README](../README.md#run-with-docker). Automated tests cover the Bridge against a real Audiobookshelf; only this checklist covers Sonos and iOS (PRD #1, "Testing Decisions"). Terms are those of [GLOSSARY.md](../GLOSSARY.md).

Copy this list into the release's pull request or issue and tick each item; a failed item blocks the release until it is fixed or recorded as a known issue.

## Setup

- [ ] The Bridge runs the release's image, and the UPnP setting in the Sonos app is enabled (Account → Privacy & Security → Connection Security → UPnP).
- [ ] The App is logged in to a Library Server holding at least one podcast episode and one long audiobook (several hours, several chapters, ideally several files).
- [ ] The Library Server shows the Progress each step below expects; check it in Audiobookshelf's web UI, not only in the App.

## Handoff then force-quit

1. Start a Handoff of an Item with Progress to a Group.
2. Force-quit the App as soon as the Group starts playing.
3. Wait at least two minutes.
4. Reopen the App.

- [ ] The Group starts at the Item's Progress and keeps playing with the App closed.
- [ ] The Item's Progress on the Library Server keeps advancing (written about every 30 seconds).
- [ ] The reopened App shows the Group playing the Item at its current position.

## Leaving the house

1. Start a Handoff of an Item to a Group; someone stays at home with it, or another device keeps the Sonos app open on that Group.
2. With Tailscale on, take the phone out of the house, off the home Wi-Fi, for at least five minutes.
3. Away from home, open the App at the same Bridge URL as at home.
4. Come back.

- [ ] The person at home (or the Sonos app) reports no pause, stop or restart while the phone was away.
- [ ] On the Library Server, the Item's Progress kept advancing while the phone was away, in steps of about 30 seconds.
- [ ] Away from home, the App reaches the Bridge at the same URL and shows the Group playing the Item.

## Both kinds of Sleep timer

Kind one pauses at the end of the current chapter (audiobook) or episode (podcast); kind two after a fixed number of minutes.

1. Start a Handoff of an audiobook mid-chapter, set a Sleep timer for the end of the chapter, and force-quit the App.
2. Start a Handoff of a podcast episode near its end, set a Sleep timer for the end of the episode, and force-quit the App.
3. Start a Handoff, set a 15-minute Sleep timer, force-quit the App and lock the phone.
4. Start a Handoff and set a 30-minute Sleep timer; force-quit the App, reopen it, extend the timer, then cancel it.
5. Start Local playback of an audiobook mid-chapter, set a Sleep timer for the end of the chapter, and lock the phone (the App stays running); then start Local playback with a 15-minute Sleep timer and lock the phone.

- [ ] Steps 1–3: each Group pauses at the chapter's end, at the episode's end, or after 15 minutes, with the App closed.
- [ ] Steps 1–3 and 5: each pause writes Progress at the paused position on the Library Server.
- [ ] Step 2: when the end-of-episode timer fires, playback has reached the episode's end, so the episode is Finished on the Library Server, and the Group stays paused or stopped: nothing else starts.
- [ ] Step 4: the reopened App shows the running Sleep timer with its time left; extending moves it later, and after cancelling, the Group plays past the original time.
- [ ] Step 5: Local playback pauses at the chapter's end and after 15 minutes, with the phone locked.

## Takeover from the Sonos app

1. Start a Handoff to a Group.
2. In the Sonos app, play something else on that Group (for example a radio station), or regroup its speakers.

- [ ] The Handoff ends: the App no longer shows the Item playing on that Group.
- [ ] The Item's Progress on the Library Server is the position at the moment of the Takeover.
- [ ] The Group plays what the Sonos app started; the Bridge doesn't take it back.

## A deep seek in a long audiobook

1. Start a Handoff of a long audiobook from its beginning.
2. Seek near the end of the book (several hours in, in a later file if it has several), then use previous and next chapter.
3. Repeat the seek in Local playback.

- [ ] Playback resumes within a few seconds at the chosen position, in the right file, with the right chapter shown.
- [ ] Progress on the Library Server is the position in the whole book, right after each seek.

## An audiobook in several files on a Group

Use an audiobook in at least three files (MP3 or M4A/M4B, as Audiobookshelf lists it), with chapters, and give the Group a queue of its own in the Sonos app first.

A failed file seek quarantines its Handoff before any Group action. If deleting it fails,
the row stays excluded from controls, supervision and replacement Progress, including after a
Bridge restart. Start a new Handoff to replace it after storage recovers; saved Progress stays
at the last confirmed position. The stream can still serve files while quarantined.

1. In Audiobookshelf, set the book's Progress to the middle of its second (or a later) file; start a Handoff of it to a Group.
2. Let it play across the end of a file into the next; keep the App closed for a minute after the change.
3. Under 15 seconds into the second or a later file, use "15 s back" from the App.
4. Use "Previous chapter" more than 3 seconds into a chapter (restart it), again at once (the chapter before), then "Next chapter" twice (each following chapter's start). Also try Previous in the first chapter (its start), and Next in the last chapter (nothing).
5. Start the book about a minute before its end and let it play to the end of the last file. Record the queue's position after stopping in `docs/research/`.

- [ ] Step 1: the Group starts in the right file at the right offset (the Sonos app shows that file and its elapsed time), within the Bridge's 14-second start budget; its play call has 4 seconds for up to 16 files plus 1 second per additional batch of at most 16. The queue holds the book's files in order, and what it held before is gone.
- [ ] Resume inside a very short first file: startup briefly pauses multi-file playback, selects the saved file and offset, then resumes, all within the existing 4-second seek allowance. Verify it never resumes in the next file, including with a slow coordinator; this pause/seek/resume sequence still needs hardware confirmation.
- [ ] Step 2: the Group moves on to the next file by itself without a gap the listener notices, and the Item's Progress on the Library Server keeps advancing in the whole book (past the first file's length), not back at the start of the file.
- [ ] Step 3: playback lands near the end of the file before, and Progress is that position in the whole book.
- [ ] Step 4: each chapter skip lands at the chapter's start, in the right file; "Next chapter" in the last chapter does nothing; Progress follows each skip.
- [ ] Step 5: the Group stops at the end of the last file, the book is Finished on the Library Server, and the App no longer shows a Handoff on the Group. Note where the Sonos app shows the queue after the stop (the last file or back at the first): the Bridge doesn't rely on it.
- [ ] Before each run, enable repeat-one, repeat-all or shuffle in the Sonos app. Starting the Handoff must disable them (`SetPlayMode NORMAL` after activating the queue), preserve ordered file advances and stop after the last file.
- [ ] Also start with crossfade enabled: record whether narration overlaps across file boundaries after queue replacement. Crossfade behavior remains hardware-unverified; the Bridge does not change it.
- [ ] Start a plain single-file Item: confirm `AddURIToQueue` works with empty metadata.
- [ ] Start a two-file book: confirm `AddMultipleURIsToQueue` works with the two empty metadata entries, before trying a large queue.
- [ ] Start a book of 17 or 33 files; record measured start time and file count in `docs/research/`. Confirm batched `AddMultipleURIsToQueue` works on hardware (16-URI cap follows SoCo, not a hardware measurement); a final batch of one uses `AddURIToQueue`. Play allowance: `4 + ceil(files / 16) - 1` seconds within the Bridge's 14-second total and App's 15.
- [ ] Check admission limits: at most 160 files without a seek, 96 with a seek, 64 when Progress must be reread and a seek reserved. A count that cannot fit without a reread answers `item_not_playable`; when a start waited or saw a turn end while resolving, counts that fit without rereading but not with it answer retryable `group_failed`. Slow resolving/waiting can also cause `group_failed` within those limits. Larger queues may reduce a replacement's Progress-write allowance enough to time out, leaving the previous listener at their last cadence write.

## Local playback while locked, with a phone call and with AirPlay

1. Start Local playback of an Item ("Play on this phone", in German "Auf diesem Telefon abspielen"; "Play on…" / "Abspielen auf…" is a Handoff to a Group instead); switch to another app for a minute, then lock the phone.
2. While it plays locked, use the lock screen's play/pause, 15 seconds back and 30 seconds forward; then the same in Control Center.
3. Receive a phone call; end it.
4. Route the phone's audio to an AirPlay speaker through iOS, then back to the phone; then to Bluetooth headphones, and take them off.
5. Away from home, on mobile data with Tailscale, start Local playback again.

- [ ] Playback continues with the phone locked, and the lock screen shows the Item's title and artwork.
- [ ] The lock-screen controls work, and Progress follows them on the Library Server.
- [ ] Right after the start and after each skip, the lock screen's elapsed time shows the new position (not the old one, nor 0:00), and keeps counting from there.
- [ ] Pause or Stop within a second of "Play on this phone" keeps the Progress: the Library Server holds where it started, not 0.
- [ ] Before the check, play an Item of the podcast or audiobook Library and set Playback speed to 1.0× in Now playing. Then play an Item of it with Progress on this phone: 30 seconds after "Play on this phone", the Library Server holds the start plus about 30 seconds (not about 30).
- [ ] The call pauses playback, and it resumes when the call ends.
- [ ] Playback moves to the AirPlay speaker and back without restarting the Item or losing its position.
- [ ] Bluetooth headphones play it; taking them off pauses it, and Progress shows where.
- [ ] Over Tailscale it plays as at home.

## Local playback at 1.5× from the lock screen, headphones and a call

1. In Now playing, choose 1.5× ("1,5×" in German) for an Item playing on the phone; lock the phone.
2. Note the lock screen's elapsed time, and watch it for 20 seconds by a clock.
3. Use the lock screen's play/pause, 15 seconds back and 30 seconds forward; then the same in Control Center.
4. With wired or Bluetooth headphones, pause and play from their controls.
5. Receive a phone call; end it.
6. Unlock and open Now playing.
7. Over mobile data, "Play on this phone" an Item with Progress and choose 2.0× right away, within a second; then 30 seconds forward and choose 1.25× right away; then pause, 30 seconds forward and choose 1.5× right away. Lock the phone after each and look at the lock screen. Repeat if the seek has already settled before you change speed.
8. After the checks, restore 1.0× in Now playing for each podcast or audiobook Library whose speed you changed.

- [ ] While playing, the elapsed time advances about 30 seconds in those 20 seconds (1.5 seconds of the Item per second). Pause and check that Progress on the Library Server matches the paused position.
- [ ] While paused, the elapsed time stands still.
- [ ] 15 seconds back and 30 seconds forward move it by 15 and 30 seconds of the Item, not 1.5 times that.
- [ ] After the lock screen's and Control Center's play, the headphones' play and the end of the call, it plays on at 1.5×, and Now playing still marks 1.5×.
- [ ] A speed chosen right after the start or a skip keeps the lock screen's elapsed time at the start's or skip's position (not the old one, nor 0:00), counting on from there at the new speed; paused, it stands still there and the Item stays paused.
