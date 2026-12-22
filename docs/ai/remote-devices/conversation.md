# Talking with ottospace from a headset (design note, 2026-12-21)

Status: proposed. Nothing here is built. It builds on [plan.md](plan.md) (§7 audio to text, the
dev transport's `POST voice` and `POST say`) and [vr-app.md](vr-app.md).

## Today

The user holds the talk control, speaks and lets go. The whole clip goes up as `POST voice` or
`POST say`; the Mac hears it whole (the chosen engine: Apple's, or Whisper or Parakeet when its
model is in), then the say router decides what to do. The router is kept running between says, so
a follow-up hears the says before it. Nothing is said back: the answer is on a panel.

It is a walkie-talkie: nothing happens until the user lets go, and the reply is only seen.

## Steps, in order

1. **Words as you speak.** The stream of §7 (`OPEN /v1/speech`: settled and volatile words) in
   place of the clip. The recognisers dictation uses already give words while they hear. The
   router starts when the user lets go, not after the upload and a whole decode. The largest
   gain for the least new machinery.
2. **Point and speak.** What the user's ray is on goes in the say's `context` (task, pane,
   card), so "this one", "that task" and "the other one" name it. The kept router's context makes
   "and that one too" work. Pointing is free in a headset; it is the desktop's missing half.
3. **Spoken replies, only for what needs the user.** A card's question in one sentence, with its
   recommendation; never activity; the rest batched, as everywhere (CLAUDE.md, Human attention).
   Speaking over a reply ends it. A short sound for heard, working and done, so a mark need not
   be looked at.
4. **Decisions by voice.** "Yes", "no", "do it" answer the card in front, for a low-risk card
   only. A destructive one keeps a gesture.
5. **Hands-free, last.** A mode the user turns on, shown while on, with one way out: the mic open,
   a turn starting when the user faces or points at a pane and speaks, ending at a pause. It needs
   a real voice-activity model; ottospace's pause gate (a level below which a stretch is silence)
   is a start, not enough against false starts. Holding to talk stays. The riskiest step: a false
   start acts on the user's work.

## Measures

- From the end of speech to the action shown, p50 and p95. The baseline: today's upload, decode
  and route.
- Acts the user did not mean, per hour: false starts, a misheard "this". Each step improves the
  first and does not worsen the second.

## Rules kept

- The words are never in the state and never logged; the audio is dropped once heard (§7).
- Nothing spoken runs in a terminal until the user presses Enter (dictation's rule 4).
- vr-app.md's "the mic opens only while the user holds its control" gains one case with step 5:
  "or while the hands-free mode the user turned on is on".

## Open questions

- Spoken replies from the headset's own voice or the Mac's: the headset keeps the sound local and
  interrupting simple; the Mac's voice is better.
- Where voice activity is detected: the headset, before sending, or the Mac.
- Whether Parakeet hears headset audio better than Apple's recogniser: unmeasured.

First: steps 1 and 2. Step 5 waits until they have settled.
