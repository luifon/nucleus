// The browser side of the passkey confirmation (ADR-040 §6). The server
// sends WebAuthn options with base64url strings in place of buffers and
// expects the results the same way; these helpers convert both directions
// and run the two ceremonies. `credentials` is injectable for tests.

import type { AssertionResponse, CreationOptions, RegistrationResponse, RequestOptions } from "@/lib/api";

export function fromB64url(s: string): Uint8Array<ArrayBuffer> {
  const b64 = s.replace(/-/g, "+").replace(/_/g, "/") + "===".slice((s.length + 3) % 4);
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

export function toB64url(buf: ArrayBuffer | ArrayBufferView): string {
  const bytes = buf instanceof ArrayBuffer ? new Uint8Array(buf) : new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength);
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

export function creationOptions(o: CreationOptions): PublicKeyCredentialCreationOptions {
  return {
    challenge: fromB64url(o.challenge),
    rp: o.rp,
    user: { id: fromB64url(o.user.id), name: o.user.name, displayName: o.user.displayName },
    pubKeyCredParams: o.pubKeyCredParams.map((p) => ({ type: "public-key", alg: p.alg })),
    excludeCredentials: o.excludeCredentials.map((c) => ({ type: "public-key", id: fromB64url(c.id) })),
    authenticatorSelection: {
      residentKey: o.authenticatorSelection.residentKey as ResidentKeyRequirement,
      userVerification: o.authenticatorSelection.userVerification as UserVerificationRequirement,
    },
    attestation: o.attestation as AttestationConveyancePreference,
    timeout: o.timeout,
  };
}

export function requestOptions(o: RequestOptions): PublicKeyCredentialRequestOptions {
  return {
    challenge: fromB64url(o.challenge),
    rpId: o.rpId,
    allowCredentials: o.allowCredentials.map((c) => ({ type: "public-key", id: fromB64url(c.id) })),
    userVerification: o.userVerification as UserVerificationRequirement,
    timeout: o.timeout,
  };
}

/** The parts of a PublicKeyCredential these helpers read. */
type Credential = {
  rawId: ArrayBuffer;
  response: {
    clientDataJSON: ArrayBuffer;
    attestationObject?: ArrayBuffer;
    authenticatorData?: ArrayBuffer;
    signature?: ArrayBuffer;
    userHandle?: ArrayBuffer | null;
  };
};

export function registrationResponse(c: Credential): RegistrationResponse {
  if (!c.response.attestationObject) throw new Error("the authenticator returned no attestation");
  return {
    id: toB64url(c.rawId),
    client_data_json: toB64url(c.response.clientDataJSON),
    attestation_object: toB64url(c.response.attestationObject),
  };
}

export function assertionResponse(c: Credential): AssertionResponse {
  if (!c.response.authenticatorData || !c.response.signature) throw new Error("the authenticator returned no signature");
  return {
    id: toB64url(c.rawId),
    client_data_json: toB64url(c.response.clientDataJSON),
    authenticator_data: toB64url(c.response.authenticatorData),
    signature: toB64url(c.response.signature),
    user_handle: c.response.userHandle ? toB64url(c.response.userHandle) : null,
  };
}

type Credentials = Pick<CredentialsContainer, "create" | "get">;

export function passkeysSupported(): boolean {
  return typeof window !== "undefined" && "PublicKeyCredential" in window && !!navigator.credentials;
}

/** `navigator.credentials.get` for the server's options. */
export async function assert(o: RequestOptions, credentials: Credentials = navigator.credentials): Promise<AssertionResponse> {
  const c = await credentials.get({ publicKey: requestOptions(o) });
  if (!c) throw new Error("no passkey was chosen");
  return assertionResponse(c as unknown as Credential);
}

/** `navigator.credentials.create` for the server's options. */
export async function create(o: CreationOptions, credentials: Credentials = navigator.credentials): Promise<RegistrationResponse> {
  const c = await credentials.create({ publicKey: creationOptions(o) });
  if (!c) throw new Error("no passkey was made");
  return registrationResponse(c as unknown as Credential);
}
