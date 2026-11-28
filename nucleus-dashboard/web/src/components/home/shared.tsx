import type { CSSProperties, ReactNode } from "react";
import type { HomeNote } from "@/lib/api/generated/HomeNote";

export const palette = ["#ffca68", "#62dcff", "#c794ff", "#73e9ac", "#ff91bf", "#89aaff", "#ffad72"];

export function color(name: string) {
  return palette[Array.from(name).reduce((sum, char) => sum + (char.codePointAt(0) ?? 0), 0) % palette.length];
}

export function Tile({ title, accent, kind, actions, bodyProps, scrollBody, children }: {
  title: string; accent: string; kind?: string; actions?: ReactNode;
  scrollBody?: boolean;
  bodyProps?: { tabIndex?: number; "aria-label"?: string };
  children: ReactNode;
}) {
  return <section className={`home-tile ${kind ?? ""}`} style={{ "--home-accent": accent } as CSSProperties} aria-label={title}>
    <header><h2>{title}</h2>{actions}</header>
    <div className={scrollBody ? "home-tile-body home-scroll" : "home-tile-body"} {...bodyProps}>{children}</div>
  </section>;
}

export function SourceError({ error, retained }: { error: string | null; retained?: boolean }) {
  if (!error) return null;
  return <p className="home-warning" role="status">{error}{retained && " Showing the last successful refresh."}</p>;
}

export function NoteLink({ note, vault, label }: { note: HomeNote; vault: string; label?: string }) {
  const url = new URLSearchParams({ vault, file: note.path.replace(/\.md$/i, "") });
  return <a className="home-link" href={`obsidian://open?${url}`}>{label ?? note.title}</a>;
}

export function FolderLink({ folder, vault, label }: { folder: string; vault: string; label: string }) {
  const query = `path:${JSON.stringify(`${folder}/`)}`;
  return <a className="home-link" href={`obsidian://search?vault=${encodeURIComponent(vault)}&query=${encodeURIComponent(query)}`}>{label}</a>;
}

const dateOnly = /^\d{4}-\d{2}-\d{2}$/;
const timestamp = /^\d{4}-\d{2}-\d{2}[Tt ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:[Zz]|[+-]\d{2}:\d{2})$/;

function parseDisplayDate(value: string) {
  const isDay = dateOnly.test(value);
  if (!isDay && !timestamp.test(value)) return null;
  const day = new Date(`${value.slice(0, 10)}T00:00:00Z`);
  if (Number.isNaN(day.getTime()) || day.toISOString().slice(0, 10) !== value.slice(0, 10)) return null;
  const instant = isDay ? day : new Date(value);
  return Number.isNaN(instant.getTime()) ? null : instant;
}

const shortDate = { month: "short", day: "numeric" } as const;

export function SettingWarning({ active }: { active?: boolean }) {
  return active ? <p className="home-warning" role="status">A Home setting is invalid. Using defaults.</p> : null;
}

export function displayDate(value: string, timezone: string, options: Intl.DateTimeFormatOptions = shortDate) {
  const isDay = dateOnly.test(value);
  const instant = parseDisplayDate(value);
  if (!instant) return "Date unavailable";
  return new Intl.DateTimeFormat(undefined, { ...options, timeZone: isDay ? "UTC" : timezone }).format(instant);
}

export function dateInput(value: string, timezone: string) {
  const isDay = dateOnly.test(value);
  const instant = parseDisplayDate(value);
  if (!instant) return "";
  if (isDay) return value;
  const parts = new Intl.DateTimeFormat("en", {
    timeZone: timezone, year: "numeric", month: "2-digit", day: "2-digit",
  }).formatToParts(instant);
  return ["year", "month", "day"].map((key) => parts.find((part) => part.type === key)?.value).join("-");
}
