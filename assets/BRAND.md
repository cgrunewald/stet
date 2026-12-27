# Stet

*Stet* is a proofreader's mark. Written in the margin beside a correction, with
a row of dots under the words in question, it means "let it stand": ignore the
change, keep what was there. It is the oldest way of rejecting a suggestion,
which is half of what this editor's review mode is for.

## The mark

- **Icon** (`icon.png`): a serif lowercase *s* in paper over five vermilion
  dots, on the ink tile every Solander app shares. The dots are the stet mark.
- **Wordmark** (`banner.jpg`, `wordmark-tile.jpg`): *stet* in a serif book
  face on ink, dotted beneath, followed by a text cursor.

Write the product name as **Stet** in prose and `stet` where it is the command.

## Colour

| Role | Light (`stet`) | Dark (`stet-ink`) |
|---|---|---|
| Paper / ground | `#fbf7f0` | `#12151f` |
| Ink / text | `#1b1e27` | `#f3eee4` |
| Vermilion (cursor, selection, the dots) | `#d9432f` | `#ef6a55` |
| Rules | `#d8d1c5` | `#3a4052` |
| Ink blue (links, math) | `#3b4766` | `#b7c0d8` |

Vermilion is the proofreader's red pencil. It is the only accent; use it for
the one thing on screen that marks where you are. Links, code and list
markers are shades of ink. Three things keep a color because it carries
meaning: suggestions and errors (green, and a madder red that is not the
vermilion), search matches, and the inside of code blocks. A test in
`crates/stet-core/src/theme.rs` holds the two themes to this.

The two built-in themes carry these colours into the editor and are the
default. The ArchDev catalog themes sit alongside them unchanged.

The palette, the icon and the typefaces are the Solander suite's, from its
brand guide. The interface is set in Inter and code in JetBrains Mono where
they are installed; a writing face from iA Writer, if there is one, comes first.

## How the art was made

The icon is a drawing (`src/icon.svg`), its *s* the outline of Newsreader's:

```console
rsvg-convert -w 1024 -h 1024 assets/src/icon.svg -o assets/icon.png
```

The wordmark was generated with image models through
`archdev agents run --image`.
