# Live transcript latency, every run (2026-11-28/29, this machine, isolated daemon)

Voice start (player start + measured leading silence) to the first word drawn on screen. The first word was an interim word in every run. The machine was shared with a Docker build during these runs; the load average is given.

| Run | Load avg | Extension tab+mic | Ext. Dictation | Ext. Think | Native Record (speech at Record) | Native Think | Phone own mic | Notes |
|---|---|---|---|---|---|---|---|---|
| run1 | ~20 | 1421 / 1385 | - | - | - | - | - | dashboard / phone |
| run2 | ~40 | - | - | - | 1421 / 1455 | 814 | 3465 / 3472 | phone cause not found (later runs 265-365 ms) |
| run3 | ~40 | - | - | - | - | - | 359 / 365 | phone only |
| run5 | 40-47 | **9040 / 9038** | - | - | 1171 / 1172 | 781 | 340 / 340 | Docker build at full load |
| run6 | ~17 | 502 / 498 | - | - | - | - | - | extension only |
| final | ~22 | 504 / 502 | - | - | 1148 / 1160 | 785 | 320 / 320 | 59/59 checks |
| final2 | 23-33 | 1386 / 1382 | **1517 / 1517** | 1400 / 1402 | 1369 / 1369 | 769 | 261 / 265 | 79/81 checks: only the 1.5 s budget for Ext. Dictation missed (by 17 ms) |

How the daemon log (`first live words`: audio on disk compared with how far the words reach) splits the time: Deepgram answers within 0.1 to 0.3 s of the audio reaching the daemon. The rest is how much speech Deepgram waits for before its first interim (0.3 to 1.2 s), plus the extension's 200 ms speech-gate delay on extension recordings.
