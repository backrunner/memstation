# Shared Manager UI components

Use `apps/manager/src/lib/components/ui/CollapsibleSection.svelte` for filters, record metadata, identity details, task forms, chat tools, and debugging information. Avoid native `details/summary` elements and page-specific styles for toggle buttons.

## Information hierarchy

Use grouping, alignment, spacing, and inline actions to show how content and controls relate. Omit secondary labels and descriptions that repeat a page, section, or disclosure heading.

Keep field labels, accessible names, permission scopes, the meaning of historical facts, missing cost data, and the consequences of destructive actions explicit. Keep guidance visible only when it helps the user make the current decision. Show operational details and raw data on demand. Empty states should identify what is missing and any necessary next step without repeating headings or explaining obvious actions.

## Usage

```svelte
<CollapsibleSection title="Record details">
  <JsonView value={record.metadata} />
</CollapsibleSection>

<CollapsibleSection title="Filters" count={activeCount || undefined} variant="toolbar">
  {#snippet icon()}<SlidersHorizontal size={16} />{/snippet}
  <!-- Standard form controls still submit their values in native forms when collapsed. -->
</CollapsibleSection>
```

| Prop | Purpose |
| --- | --- |
| `title` | Required heading that also provides the button's accessible name. |
| `count` | Optional count displayed as `Title (2)`. Keep the count out of `title`. |
| `description` | Optional text linked to the button as its accessible description. |
| `icon` | Optional snippet for a meaningful icon. Screen readers skip the icon to avoid repeating the label. |
| `open` | Collapsed by default. Supports `bind:open`. Bind `disabled` while an operation is in progress. |
| `variant` | `plain` displays details with a divider, `panel` creates a standalone panel, and `toolbar` provides a compact filter button. |
| `contentClass` / `class` | Extend the layout without overriding shared rules for expansion, focus, or sizing. |
| `header` | Place the supplied trigger snippet in a combined toolbar. Render it exactly once. |

`FilterToolbar` already uses this component. Prefer `FilterToolbar` on pages with search and primary actions. Use `variant="toolbar"` for standalone collapsible filters.

## Design and behavior

- Align headings, counts, icons, and disclosure arrows consistently. Use a light green background and dark green accents for expanded sections. Give hover and keyboard focus distinct states. Separate details with dividers and reserve full borders for standalone panels.
- Keep styles in the component. Remove obsolete disclosure rules from `app.css` and page-specific styles for `summary`. Reuse existing design tokens without adding dependencies.
- Let Bits UI manage the button, `aria-expanded`, `aria-controls`, and content visibility. Enter and Space toggle the section. Collapsed content is inert and outside the tab order.
- Keep content in the DOM so collapsing a section preserves form and editor state. Native GET forms still submit values from hidden fields. When constraint validation identifies an invalid control in a collapsed section, expand the section, focus the control, and show the validation message.
- Clip expand and collapse animations to the section to prevent overlap with subsequent content. Respect `prefers-reduced-motion`. Provide touch targets of at least 44px on mobile.

## Regression checks

Browser regression tests should cover submission with collapsed fields, hydration after server rendering, keyboard navigation and focus, automatic expansion for invalid fields,
reduced motion, and both desktop and narrow layouts. Tests with fixtures cannot establish that the UI works with a live backend or on a physical phone.
Store screenshots, check counts, and per-run results in a local directory ignored by Git.

## Workspace selection and navigation

Use `workspaces/WorkspacePicker.svelte` for workspace navigation with server-side search and pagination. It uses Bits UI Popover. Keep `SelectField` for ordinary form dropdowns. Avoid simulating a select with a plain button and arrow character or opening a large centered dialog to switch workspaces.

- Display the workspace name in a fixed-height control with a Lucide arrow and truncate it with an ellipsis when needed. Show the current Owner separately in the context bar.
- Position the panel near its trigger. Show the name and Owner on separate lines. Mark the current workspace with a checkmark and `aria-current`. Selecting it again closes the panel and preserves the detail view, generation, and URL.
- Focus the search field on open. Enter submits. Escape or a click outside closes the panel and returns focus to the trigger. Use real links for workspace navigation. Switching workspaces returns to the list and retains the applicable section and filters. Keep the existing confirmation prompt for leaving with an unsaved draft.
- Send search, first-page, next-page, and retry requests to the server. Prevent stale responses from updating a panel that has been closed and reopened. Limit the width on narrow screens and allow scrolling on short screens. Keep the page usable without a blocking overlay.

## Metadata and control alignment

`MetadataRow.svelte` accepts `items`, filters out empty values, and uses wrapping text and spacing to display related information side by side. Preserve spaces in copied text and accessible names. Avoid dot separators, vertical bars, and repeated pills.

```svelte
<MetadataRow items={[`${record.message_count} messages`, `${record.total_tokens} tokens`, record.finalize_status]} />
```

Write descriptions in natural sentences. Avoid replacing dot separators with other decorative characters. Align the bottoms of search fields and submit buttons. On narrow screens, give the Key Memory search field its own full row and align Apply and New key memory on the next row. Follow the shared focus, sizing, and touch rules for forms, buttons, Select, Dialog, and collapsible sections.

## Component directories

Place basic interactions such as form controls, disclosures, and confirmations in `ui/`. Put page headers, filter bars, and section navigation in `layout/`, Markdown, code, and JSON views in `content/`, and charts in `charts/`. Keep components for memory, Agents, workspaces, configuration, Targets, and chat in their respective feature directories. Import components through `#lib/components/<category>/<component>.svelte`. Base components must never import feature components.
