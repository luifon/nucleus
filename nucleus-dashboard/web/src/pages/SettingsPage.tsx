import {useState} from "react";
import PageShell from "@/components/PageShell";
import {preparePush,storePush} from "@/lib/api/swarm";
function bytes(s:string):Uint8Array<ArrayBuffer> {const b=atob(s.replace(/-/g,"+").replace(/_/g,"/"));return Uint8Array.from(b,c=>c.charCodeAt(0));}
export default function SettingsPage() {
  const [state,setState]=useState(""); const [busy,setBusy]=useState(false);
  async function enable() {
    setBusy(true);
    try {
      if(!window.isSecureContext||!("serviceWorker" in navigator)||!("PushManager" in window))throw new Error("Phone notifications are unavailable in this browser. Open this dashboard over HTTPS in a browser that supports Web Push.");
      const permission=await Notification.requestPermission();
      if(permission!=="granted")throw new Error("Notification permission was not granted. Change this site's notification permission to try again.");
      const key=await preparePush();
      const registration=await navigator.serviceWorker.register("/api/swarm-push-worker.js",{scope:"/"});
      await navigator.serviceWorker.ready;
      const old=await registration.pushManager.getSubscription();
      const subscription=old??await registration.pushManager.subscribe({userVisibleOnly:true,applicationServerKey:bytes(key.public_key)});
      const q=subscription.toJSON();
      if(!q.endpoint||!q.keys?.p256dh||!q.keys?.auth)throw new Error("The browser did not supply a complete subscription.");
      await storePush({endpoint:q.endpoint,p256dh:q.keys.p256dh,auth:q.keys.auth});
      setState("This phone is subscribed. It will receive one notification if Nucleus has no primary.");
    } catch(e) {setState(e instanceof Error?e.message:"Could not subscribe this phone.");}
    finally {setBusy(false);}
  }
  return <PageShell title="settings" subtitle="Phone notifications belong to this dashboard instance.">
    <p className="mb-4 text-sm">On the primary's dashboard, enable notifications once on each phone. On browsers that require an installed web app, add this dashboard to the phone's Home Screen first and open it there.</p>
    <button disabled={busy} onClick={enable} className="rounded border border-[var(--color-nucleus-border)] px-3 py-2 text-sm hover:text-[var(--color-nucleus-accent)]">{busy?"subscribing…":"Enable phone notifications"}</button>
    {state&&<p role="status" className="mt-4 whitespace-pre-wrap text-sm">{state}</p>}
  </PageShell>;
}
