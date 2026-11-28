import { isAbsolute } from "node:path";
import { pathToFileURL } from "node:url";

const entry = process.env.VIVID_CONFORMANCE_JS_ENTRY ?? "../dist/index.js";
export default await import(isAbsolute(entry) ? pathToFileURL(entry).href : entry);
