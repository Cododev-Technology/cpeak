import type { CpeakRequest, CpeakResponse, Next } from "../types";
import { Buffer } from "node:buffer";
import { frameworkError, ErrorCode } from "../index";

function isForm(contentType: string | undefined) {
  return !!contentType
    ?.toLowerCase()
    .startsWith("application/x-www-form-urlencoded");
}

function toObject(rawBody: string) {
  const fields = new Map<string, string | string[]>();

  for (const [key, value] of new URLSearchParams(rawBody)) {
    const existing = fields.get(key);
    if (existing === undefined) fields.set(key, value);
    else if (Array.isArray(existing)) existing.push(value);
    else fields.set(key, [existing, value]);
  }

  return Object.fromEntries(fields);
}

const parseForm = (options: { limit?: number } = {}) => {
  const limit = options.limit || 1024 * 1024;

  return (req: CpeakRequest, res: CpeakResponse, next: Next) => {
    if (!isForm(req.headers["content-type"])) return next();

    const chunks: Buffer[] = [];
    let bytesReceived = 0;

    const onData = (chunk: Buffer) => {
      bytesReceived += chunk.length;

      if (bytesReceived > limit) {
        req.pause();
        req.removeListener("data", onData);
        req.removeListener("end", onEnd);

        next(
          frameworkError(
            "Form body too large",
            onData,
            ErrorCode.PAYLOAD_TOO_LARGE,
            413
          )
        );

        return;
      }

      chunks.push(chunk);
    };

    const onEnd = () => {
      req.body = toObject(Buffer.concat(chunks).toString("utf-8"));
      next();
    };

    req.on("data", onData);
    req.on("end", onEnd);
  };
};

export { parseForm };
