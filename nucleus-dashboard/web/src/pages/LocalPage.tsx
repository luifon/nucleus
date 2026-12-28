import { useParams } from "react-router-dom";
import { AppWindow, ExternalLink, TriangleAlert } from "lucide-react";
import PageShell from "@/components/PageShell";
import EmptyBox from "@/components/EmptyBox";
import { useFetch } from "@/lib/hooks";
import { getLocalPages, type LocalPageView } from "@/lib/api";

// A local page (ADR-053): the operator's own static page, shown in a frame
// that fills the content area. The list gives the frame's whole `sandbox`
// (`allow-scripts`, and for a page with `new_tab_links = true` also
// `allow-popups allow-popups-to-escape-sandbox`, so that its links can open a
// new tab). It never has `allow-same-origin`, so the frame has an opaque
// origin: its scripts run but cannot read the dashboard's cookies, storage
// or page, and cannot call the dashboard's API. A static page without a
// sandbox in the list gets no frame, because an iframe without the attribute
// has no restrictions. The list is read again on every visit, so the frame
// URL carries a fresh grant.
//
// A live page is a web app at another origin, framed by its own address.
// `allow-same-origin` gives it its own origin's storage and cookies, never
// the dashboard's (the server refuses an address on the dashboard's own
// origin or host). No `allow` features, no popups, no top navigation. The
// line above the frame names the outside host and links to the page in a
// new tab. The browser does not tell this page when the other app refuses
// to be framed (X-Frame-Options, frame-ancestors), so the hint under the
// title is always shown.

/** The sandbox of a live page's frame. */
export const LIVE_SANDBOX = "allow-scripts allow-same-origin allow-forms allow-downloads";

/** A live page: the line with its title, its host and the new-tab link,
 *  the hint for an app that refuses to be framed, and the frame. */
export function LiveFrame({ title, url }: { title: string; url: string }) {
  let host = url;
  try {
    host = new URL(url).host;
  } catch {
    // The server checked the address; keep it as written if it does not parse here.
  }
  return (
    <div className="flex h-full w-full flex-col">
      <div className="border-b border-[var(--color-nucleus-border)] px-3 py-1.5 font-mono text-xs">
        <div className="flex items-center gap-3">
          <span className="text-[var(--color-nucleus-text)]">{title}</span>
          <span className="text-[var(--color-nucleus-faint)]">outside address: {host}</span>
          <a
            href={url}
            target="_blank"
            rel="noopener noreferrer"
            referrerPolicy="no-referrer"
            className="ml-auto inline-flex items-center gap-1 text-[var(--color-nucleus-accent)] hover:underline"
          >
            open in a new tab <ExternalLink size={12} aria-hidden />
          </a>
        </div>
        <p className="mt-0.5 text-[10px] text-[var(--color-nucleus-faint)]">
          If the frame stays empty or shows an error, that app does not allow this dashboard to frame it (X-Frame-Options or
          frame-ancestors, set on that app).
        </p>
      </div>
      <iframe
        key={url}
        src={url}
        title={title}
        sandbox={LIVE_SANDBOX}
        referrerPolicy="no-referrer"
        className="block w-full flex-1 border-0 bg-[var(--color-nucleus-bg)]"
      />
    </div>
  );
}

export default function LocalPage() {
  const { slug = "" } = useParams();
  const pages = useFetch((signal) => getLocalPages(signal), [slug]);
  return <LocalPageBody slug={slug} pages={pages.data} error={pages.error} loading={pages.loading} />;
}

/** The page for `slug` from the list: the frame, or the reason it is not
 *  shown in the dashboard's empty state. */
export function LocalPageBody({
  slug,
  pages,
  error,
  loading,
}: {
  slug: string;
  pages: LocalPageView[] | null;
  error: string | null;
  loading: boolean;
}) {
  if (error) {
    return (
      <PageShell title={slug}>
        <EmptyBox Icon={TriangleAlert}>the list of local pages could not be read: {error}</EmptyBox>
      </PageShell>
    );
  }
  if (!pages) {
    return (
      <PageShell title={slug}>
        <EmptyBox Icon={AppWindow}>{loading ? "loading…" : "no answer"}</EmptyBox>
      </PageShell>
    );
  }
  const page = pages.find((p) => p.slug === slug && p.available) ?? pages.find((p) => p.slug === slug);
  if (!page) {
    return (
      <PageShell title={slug}>
        <EmptyBox Icon={AppWindow}>
          no local page has the slug "{slug}"; local pages are set in [[dashboard.local_pages]] of nucleus.toml
        </EmptyBox>
      </PageShell>
    );
  }
  if (!page.available || !page.frame_url) {
    return (
      <PageShell title={page.title || slug}>
        <EmptyBox Icon={TriangleAlert}>not available: {page.reason ?? "no reason given"}</EmptyBox>
      </PageShell>
    );
  }
  if (page.kind === "live") {
    return <LiveFrame title={page.title} url={page.frame_url} />;
  }
  if (!page.sandbox) {
    return (
      <PageShell title={page.title || slug}>
        <EmptyBox Icon={TriangleAlert}>not available: the dashboard gave no sandbox for this page</EmptyBox>
      </PageShell>
    );
  }
  return (
    <iframe
      key={page.frame_url}
      src={page.frame_url}
      title={page.title}
      sandbox={page.sandbox}
      referrerPolicy="no-referrer"
      className="block h-full w-full border-0 bg-[var(--color-nucleus-bg)]"
    />
  );
}
