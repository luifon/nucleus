import {expect,test} from "vitest";
import {renderToStaticMarkup} from "react-dom/server";
import {SwarmView} from "./SwarmPage";
test("the swarm renders reports and notices as literal text and explains unknown times",()=>{
 const html=renderToStaticMarkup(<SwarmView snapshot={{approval_review_term:null,enabled:true,state:"Nucleus has no primary",nodes:[{name:"<img onerror=send()>",role:"worker",term:4,remaining_ms:null,clone_age_ms:null,returning:true,open:3,waiting:2,closed:1,tailnet_key_expiry_wall:null,last_messages:["Action notice sent"],problems:["<script>act</script>"],copy:"none: may not be named primary until it receives a confirmed copy from the primary's clones"}],messages:[{node:"node-a",body:"<a href=outside>act</a>",state:"sent",at_wall:1}],history:["return"]}}/>);
 expect(html).toContain("&lt;script&gt;");expect(html).not.toContain("<script>");expect(html).not.toContain("<img");expect(html).not.toContain("<a ");expect(html).toContain("not determined");expect(html).toContain("3 open");expect(html).toContain("Nucleus has no primary");expect(html).toContain("Confirmed copy: none: may not be named primary");
});
