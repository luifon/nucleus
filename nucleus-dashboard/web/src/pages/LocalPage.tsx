import { useParams } from "react-router-dom";
import { AppWindow, TriangleAlert } from "lucide-react";
import PageShell from "@/components/PageShell";
import EmptyBox from "@/components/EmptyBox";
import { useFetch } from "@/lib/hooks";
import { getLocalPages, type LocalPageView } from "@/lib/api";

// A local page (ADR-053): the operator's own static page, shown in a frame
// that fills the content area. `sandbox="allow-scripts"` without
// `allow-same-origin` gives the frame an opaque origin: its scripts run but
// cannot read the dashboard's cookies, storage or page, and cannot call the
// dashboard's API. The list is read again on every visit, so the frame URL
// carries a fresh grant.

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
  return (
    <iframe
      key={page.frame_url}
      src={page.frame_url}
      title={page.title}
      sandbox="allow-scripts"
      referrerPolicy="no-referrer"
      className="block h-full w-full border-0 bg-[var(--color-nucleus-bg)]"
    />
  );
}
