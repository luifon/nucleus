import { describe, expect, test } from "vitest";
import type { CreationOptions, RequestOptions } from "@/lib/api";
import { assert, create, creationOptions, fromB64url, requestOptions, toB64url } from "./passkey";

const bytes = (...b: number[]) => new Uint8Array(b);

const REQUEST: RequestOptions = {
  challenge: "AQID_-8",
  rpId: "dash.example.test",
  allowCredentials: [{ type: "public-key", id: "qrs" }],
  userVerification: "required",
  timeout: 120000,
};

const CREATION: CreationOptions = {
  challenge: "AQID_-8",
  rp: { id: "dash.example.test", name: "Nucleus" },
  user: { id: "dXNlcg", name: "operator", displayName: "Nucleus operator" },
  pubKeyCredParams: [
    { type: "public-key", alg: -7 },
    { type: "public-key", alg: -8 },
  ],
  excludeCredentials: [],
  authenticatorSelection: { residentKey: "preferred", userVerification: "required" },
  attestation: "none",
  timeout: 120000,
};

describe("passkey helpers", () => {
  test("base64url round-trips without padding and with - and _", () => {
    const b = bytes(1, 2, 3, 0xff, 0xef);
    expect(toB64url(b)).toBe("AQID_-8");
    expect(Array.from(fromB64url("AQID_-8"))).toEqual(Array.from(b));
    expect(Array.from(fromB64url(toB64url(bytes(0xfb, 0xff))))).toEqual([0xfb, 0xff]);
    expect(toB64url(new Uint8Array(0))).toBe("");
  });

  test("the server's options become WebAuthn buffers", () => {
    const r = requestOptions(REQUEST);
    expect(Array.from(r.challenge as Uint8Array)).toEqual([1, 2, 3, 0xff, 0xef]);
    expect(r.rpId).toBe("dash.example.test");
    expect(r.userVerification).toBe("required");
    expect(toB64url(r.allowCredentials![0].id as Uint8Array)).toBe("qrs");
    const c = creationOptions(CREATION);
    expect(new TextDecoder().decode(c.user.id as Uint8Array)).toBe("user");
    expect(c.pubKeyCredParams.map((p) => p.alg)).toEqual([-7, -8]);
    expect(c.authenticatorSelection?.userVerification).toBe("required");
    expect(c.attestation).toBe("none");
  });

  test("the ceremonies send base64url results back", async () => {
    const seen: unknown[] = [];
    const fake = {
      get: async (o: CredentialRequestOptions) => {
        seen.push(o);
        return {
          rawId: bytes(9, 9).buffer,
          response: {
            clientDataJSON: bytes(1).buffer,
            authenticatorData: bytes(2).buffer,
            signature: bytes(3).buffer,
            userHandle: null,
          },
        } as unknown as Credential;
      },
      create: async () =>
        ({ rawId: bytes(7).buffer, response: { clientDataJSON: bytes(1).buffer, attestationObject: bytes(4).buffer } }) as unknown as Credential,
    };
    const a = await assert(REQUEST, fake);
    expect(a).toEqual({ id: "CQk", client_data_json: "AQ", authenticator_data: "Ag", signature: "Aw", user_handle: null });
    expect((seen[0] as CredentialRequestOptions).publicKey?.rpId).toBe("dash.example.test");
    const r = await create(CREATION, fake);
    expect(r).toEqual({ id: "Bw", client_data_json: "AQ", attestation_object: "BA" });
    await expect(assert(REQUEST, { get: async () => null, create: fake.create })).rejects.toThrow("no passkey");
  });
});
