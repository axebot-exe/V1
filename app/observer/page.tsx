import type { Metadata } from 'next';
import { ObserverView } from '@/features/observer/ObserverView';

export const metadata: Metadata = { title: 'Quant Observer' };
export default function Page() { return <ObserverView />; }
