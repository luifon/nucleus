import { jsonGet, jsonPost, qs } from "./client";
import type { AttentionEdit } from "./generated/AttentionEdit";
import type { AttentionHistory } from "./generated/AttentionHistory";
import type { AttentionHome } from "./generated/AttentionHome";
import type { AttentionItem } from "./generated/AttentionItem";
import type { Calendar } from "./generated/Calendar";
import type { FileAttention } from "./generated/FileAttention";
import type { HomeLayout } from "./generated/HomeLayout";
import type { OfflineNoteReply } from "./generated/OfflineNoteReply";
import type { StudyProgress } from "./generated/StudyProgress";
import type { VaultHome } from "./generated/VaultHome";

const base = "/api/home";

export const getHomeLayout = (signal?: AbortSignal) => jsonGet<HomeLayout>(`${base}/layout`, signal);
export const getAttention = (signal?: AbortSignal) => jsonGet<AttentionHome>(`${base}/attention`, signal);
/// 200 with the task, or 202 with the offline note the task was written as
/// while the homelab was not reachable (ADR-051).
export const fileAttention = (body: FileAttention) =>
  jsonPost<AttentionItem | OfflineNoteReply, FileAttention>(`${base}/attention`, body);
export const isOfflineNote = (reply: AttentionItem | OfflineNoteReply): reply is OfflineNoteReply =>
  "offline_note" in reply;
export const editAttention = (id: string, body: AttentionEdit) =>
  jsonPost<AttentionItem, AttentionEdit>(`${base}/attention/${encodeURIComponent(id)}`, body);
export const getAttentionHistory = (id: string, signal?: AbortSignal) =>
  jsonGet<AttentionHistory>(`${base}/attention/${encodeURIComponent(id)}/history`, signal);
export const getHomeCalendar = (date: string, period: "week" | "month", signal?: AbortSignal) =>
  jsonGet<Calendar>(`${base}/calendar${qs({ date, period })}`, signal);
export const getHomeStudy = (signal?: AbortSignal) => jsonGet<StudyProgress>(`${base}/study`, signal);
export const getHomeVault = (signal?: AbortSignal) => jsonGet<VaultHome>(`${base}/vault`, signal);
