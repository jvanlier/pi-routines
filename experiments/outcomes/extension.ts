import { Type } from '@earendil-works/pi-ai';
import type { ExtensionAPI } from '@earendil-works/pi-coding-agent';
import { fileURLToPath } from 'node:url';
import { wire } from './protocol.mjs';

export default function (pi: ExtensionAPI) {
  wire(pi, Type.Object({
    status: Type.Union([Type.Literal('success'), Type.Literal('failure'), Type.Literal('needs_attention')]),
  }, { additionalProperties: false }), Type.Object({}, { additionalProperties: false }),
  fileURLToPath(new URL('.', import.meta.url)));
}
