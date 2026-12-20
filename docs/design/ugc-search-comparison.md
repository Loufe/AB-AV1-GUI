# Post-search size validation

This pilot checks whether two window measurements help correct the size estimate that ab-av1 returns after a successful search. Its target is the settled video-only file length in bytes. These inputs become available after search and cannot inform an earlier estimate.

## Fixed comparison

Use the [public roster](ugc-source-works.md) and the four validation requests in the size manifest with BLAKE2b-256 digest `45ca53faa59f646ed13531178333faf99f8fd0e297ef24d279a8c0e882eb7921`. Keep the original capture order. Use the ten training requests only. Exclude a training row if the search lacks a positive terminal size prediction or the settled file is missing. Never train on another validation result. Keep the holdout closed.

1. Use the unmodified terminal prediction as the post-search reference. Compare it with that prediction multiplied by the median training ratio of settled file bytes to predicted bytes. This correction uses only typed predictions and historical outcomes.
2. Restrict each correction to earlier training inputs with the same codec and an oriented pixel count strictly between half and twice the target's. Require five independent works. A prediction without these five stays absent for the corrected methods. The raw prediction remains eligible.
3. Average the two recorded window means per feature per work. Test spatial information (SI) alone, mean absolute frame difference (MAFD) alone and both together. For each method use the three closest eligible training works for the median correction. Rank by the sum of absolute feature differences divided by the corresponding eligible training range. Drop constant dimensions. Break ties by capture order. Require both complete windows for the relevant features on all eligible works and the target.
4. Keep fractional byte predictions for scoring. Report coverage, signed log error and absolute log error against the reference on the same works. Use equal work weights and the [evaluation protocol](estimation.md#metrics-and-acceptance) for the median. List individual errors because the lower middle value of four errors can obscure a large miss.

This comparison separates a general correction to the terminal prediction from choosing similar historical works by content. Four validation works can reveal failure modes. They cannot qualify a collector, an interval or a production estimator.

## Validation errors

The [size pilot](ugc-size-pilot.md) yielded 14 successful searches and 28 distinct samples. Join the [window records](ugc-size-measurements.json) and [settled labels](../../crates/crfty-engine/examples/estimation/fixtures/ugc-validation.json) by capture ID. Each reference equals the final search event's `predicted_encode_size`. Every method returned all four predictions. The table gives signed log errors, with positive values for overestimates. The last row summarizes absolute errors.

| Validation work | Raw search | All eligible | SI | MAFD | SI and MAFD |
| --- | ---: | ---: | ---: | ---: | ---: |
| Lecture 1969 | +1.3431 | +0.1256 | +0.0564 | +0.0564 | +0.0564 |
| HowTo 03fd | +0.2226 | −0.9949 | −0.9949 | −0.8988 | −0.8988 |
| Animation 6f3b | +0.0554 | −0.5753 | −0.5586 | −0.5586 | −0.5586 |
| Gaming 2b92 | +0.1692 | −0.4616 | −0.4616 | −0.4449 | −0.4616 |
| Median signed | +0.1692 | −0.5753 | −0.5586 | −0.5586 | −0.5586 |
| Median absolute | 0.1692 | 0.4616 | 0.4616 | 0.4449 | 0.4616 |

The unmodified search had the smallest absolute error on three works. Each correction reduced the largest miss, on the lecture, and turned the other three overestimates into larger underestimates. Selecting neighbours by MAFD reduced median absolute error by about 4% relative to using all five eligible works. SI alone and the joint selection left that median unchanged. All four corrections performed worse than raw search on the median. Keep the raw projection and leave automatic window collection off. This pilot evaluates one correction rule on short validation clips. It does not establish the predictive value of these features for other rules or full-length sources.
