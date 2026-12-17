# Building a Touch Bar flow

The app batches source updates and input events before rendering. A Store key
acts as a signal. Writing a different value advances its version. Each layer
tracks reads during layout, and each visible cell tracks reads during paint.
A read of a missing key counts too. The next evaluation replaces the previous
read set, so a widget can switch between data sources as its state changes.

## Adding a component

1. Publish external facts through `Store::set` on the app thread. A worker
   that needs immediate feedback should wake the event loop when it has data.
2. Read the relevant keys in `hidden`, `chrome`, or `draw_content`. No list of
   redraw keys is needed. Keep visibility a function of Store inputs. A hidden
   cell keeps its index and loses its width and gap. A visibility change
   repaints the layer. Ordinary content updates repaint individual cells.
3. Use `Memo::new(compute)` for expensive derived values. The function should
   depend only on Store reads. Calling `memo.get(store)` from both layout and
   paint shares the result and subscribes both callers. See `T3ScriptsButton`.
4. For a timed update, call `store.request_frame_at(deadline)` during layout
   or paint. The earliest visible deadline limits the next event-loop wait.
   Each request lasts one evaluation. For motion, calculate progress from
   elapsed monotonic time and request another frame only while moving.
   Frame scheduling runs through the normal source refresh and display path.
   Measure both before choosing a target frame rate.

## Multi-step interactions

Model the steps as an enum owned by the widget or by the app if the flow
spans layers. Handle input events explicitly. For example, a confirmation
might move from idle to reviewing a particular request, then to submitting
it, then to success or failure. Keep the request ID in each pending state.
Ignore late completions for another request.

Return an `Action` from an input handler for work such as running a script.
Keep commands out of paint and memo functions. For release actions, capture
the target on press, check it again on release, and discard it on cancel.
A timer can repaint a control, but the handler must still check eligibility.
The app dispatches effects and publishes their results back to the Store.

Test incremental changes on the same layer and surface. Check what a tap
would hit before and after drawing, including when a held target disappears.
The test `incremental_script_reflow_keeps_touch_and_paint_together` exercises
this path. Full preview renders alone cannot detect a missed subscription.

## Choosing an update path

| Change | How it reaches the screen |
| --- | --- |
| External data | The source writes to the Store. Only readers of changed values become stale. |
| Shared JSON payload | Read with `store.json::<T>(key)`. Readers share the decoded snapshot until that key changes. Missing or invalid data returns the type's default. |
| Press, drag, release or cancel | The layer schedules the target cell as it dispatches input. Widgets own their interaction state. |
| Clock, hold threshold or countdown | Request a one-shot deadline while drawing. The layer replaces the deadline on the next evaluation. |
| Slider drag | Apply every hardware sample and schedule the visual update at the next 33 ms boundary. Read the backend signal again after release. |
| Visibility change | Evaluate layout again. Repaint the layer if its visible cells changed. |
| Layer switch, config reload, pixel shift or recovery from a render error | Repaint the full frame. |

Source sampling and painting have separate responsibilities. The app still
polls integrations that need it. For example, a visible media strip asks for
playback sampling at least once a second. The app samples battery state at
most once every two seconds on existing loop wakeups. Identical samples do
not cause repaints. A scheduled frame still passes through the event loop
and source refresh, so slow synchronous work can delay it.
