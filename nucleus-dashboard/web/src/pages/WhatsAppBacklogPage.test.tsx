import {expect,test} from "vitest";
import {renderToStaticMarkup} from "react-dom/server";
import {BacklogRecords} from "./WhatsAppBacklogPage";

test("old WhatsApp messages are literal data with no reply action",()=>{
  const html=renderToStaticMarkup(<BacklogRecords rows={[{chat_id:"fixture-chat",wa_msg_id:"fixture-message",wa_timestamp:1,received_at:"2026-01-01T00:00:00Z",text_preview:"<script>reply now</script>",reason:"older-than-backlog-limit"}]}/>);
  expect(html).toContain("fixture-chat");expect(html).toContain("&lt;script&gt;");expect(html).not.toContain("<script>");expect(html).not.toContain("<button");expect(html).toContain("Older than the backlog limit.");
});
test("messages without a reliable timestamp are explained, and an empty list is clear",()=>{
  const html=renderToStaticMarkup(<BacklogRecords rows={[{chat_id:"fixture-chat",wa_msg_id:"undated",wa_timestamp:null,received_at:"2026-01-01T00:00:00Z",text_preview:"question",reason:"missing-timestamp"}]}/>);
  expect(html).toContain("Message time unavailable");expect(html).toContain("No reliable message time");
  expect(renderToStaticMarkup(<BacklogRecords rows={[]}/>)).toContain("No messages were held");
});
