import type { Plugin } from "vite";

export const maxStreamBytes: number;
export const maxDocumentBytes: number;
export function limitPdfWorker(source: string): string;
export function pdfBudget(): Plugin;
