---
name: keeps-color
description: Make one non-destructive adjustment to a supplied photograph with Keeps local darktable tools and render one preview for human selection.
---

Use only the supplied Keeps MCP tools. No shell commands, direct file edits or full-size exports.

## Inspect the starting photo

1. Call `inspect_photo` and `get_recipe` for the named starting candidate. Retain its ID as `parentID`. For refinements start from the user's selection. Work from the supplied RAW, JPEG or HEIF without seeking a camera JPEG, a matching curve or a reference histogram.
2. Check the subject, lighting intent, exposure imbalance and color cast. Inspect faces with `preview_region` for portraits. Preserve the scene's light and plausible skin tones. Avoid lifting every shadow or turning highlights gray.
3. Follow `supportedAdjustments`. Display-referred sources currently allow only `exposureEV` and `saturation`. Keep unsupported fields unchanged. Global exposure affects the entire scene. `whiteBalanceRGB` multiplies source RGB coefficients, `contrast` and `skew` control sigmoid, and `saturation=1` is neutral.

## Prepare local corrections only when supported

- For a person, background or sky require `supportsSemanticMasks` and a listed kind. Prefer the person mask for separate subject correction. Call `generate_mask` and inspect white-on-black coverage around hair, buildings, textured clouds, horizons and excluded areas. Background excludes all detected foreground subjects. Use the returned `maskID` in a raster adjustment. Orientation is automatic. If segmentation fails or looks unreliable, stay with supported global adjustments.
- Geometry requires `supportsLocalMasks`, a listed type and orientation 1. Shapes do not identify subjects or follow sky boundaries. A gradient also affects people, trees and buildings. Never substitute geometry for a failed semantic mask.
- Normalize ellipse centers from top left by raw width and height. Radii and outward feather use the shorter raw edge. Include feather when checking spill, reduce inner radii to fit, and allow spill only when intentional and acceptable.
- Gradient rotation covers top at 0°, left at 90°, right at −90° and bottom at 180°. The anchor is the 50% line. Compression is half the transition width divided by the image diagonal.

## Adjust once and finish

Complete all observation first. Call `set_adjustments` once with `operationID`, `parentID` and absolute overrides. Supplying `localAdjustments` replaces the whole list. Each run must make a meaningful supported change distinct from both original and parent, even for an already good photo.

Call `render_preview` for the new candidate and stop. It returns a completion record without image pixels. Only after a successful render return `status` set to `ready`, the rendered `candidateID` and a short Chinese `reason` linking observations and the user's request to the intended effects. Never claim to have seen the result, inspect it, iterate, compare, score or recommend a winner. The human chooses. A later refinement is a separate run and full-size export follows adoption.
