# AccessKit Linux AT-SPI adapters

The GPUI workspace builds these two crates directly from this directory.
`unix/` is `accesskit_unix` 0.22.1 and `atspi-common/` is
`accesskit_atspi_common` 0.19.1. Both published source archives identify
upstream revision `c88605b96d04431f9c3c792464a0f2f253480e94`.
The remaining AccessKit crates come from the registry. [Upstream source](https://github.com/AccessKit/accesskit/tree/c88605b96d04431f9c3c792464a0f2f253480e94/platforms)

The source files and crate READMEs are from the published archives. The
manifests use GPUI's workspace and resolver, and the Unix crate depends on the
adjacent AT-SPI implementation. Preserve the upstream copyright notices and
the license texts in this directory when updating the bundle.

The state and action changes are in `atspi-common/src/node.rs` and its regression in
`atspi-common/src/adapter.rs`. Disabled nodes omit Enabled and Sensitive.
Read-only nodes retain the applicable ReadOnly state independently. Native
Action exposes each supported click, increment, decrement, expand or collapse
with contiguous indices. Nodes that can be disclosed report Expandable, and
Expanded while open. Enumeration and dispatch use the current tree. The numeric Value
setter also checks that the current node advertises SetValue and accepts
writes. Dispatch releases the tree read lock before calling the application.

The Unix adapter's `src/atspi/bus.rs` emits each Cache signal with one struct
argument, matching the AT-SPI Cache XML. A serialized-header regression checks
both AddAccessible and RemoveAccessible. Flattening these arguments causes
native clients to discard cache updates during node addition and removal.
When the first or last text run changes a live terminal's advertised
interfaces, the adapter refreshes its Cache item after changing the D-Bus
registrations. Ordinary updates with the same interface set leave the cached
object in place.

Run the action regression from `vivid_sdk/gui` with
`cargo test --locked -p accesskit_atspi_common native_actions_follow_the_current_node_and_remain_adapter_scoped`.
The disclosure regression is `disclosures_report_their_state_and_only_the_current_action`.
