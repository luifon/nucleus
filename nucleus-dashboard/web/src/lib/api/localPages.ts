// Local pages (ADR-053): the operator's own static pages, named in
// `[[dashboard.local_pages]]` of nucleus.toml, served by
// nucleus-dashboard/api/src/handlers/local_pages.rs. The list is a read
// route; each available page carries its frame URL with a grant.

import { jsonGet } from "./client";
import type { LocalPageView } from "./generated/LocalPageView";

export type { LocalPageView } from "./generated/LocalPageView";

/** The web app's path of a local page. */
export const localPagePath = (slug: string) => `/pages/${slug}`;

export const getLocalPages = (signal?: AbortSignal) => jsonGet<LocalPageView[]>("/api/local-pages", signal);
