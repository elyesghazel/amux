import type { Plugin } from "vite";

export const maxStreamBytes: number;
export const maxPageBytes: number;
export const maxPageOperations: number;
export function limitPdfWorker(source: string): string;
export function pdfBudget(): Plugin;
