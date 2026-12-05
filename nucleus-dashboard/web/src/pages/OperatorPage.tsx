import OperatorConfirm from "@/components/OperatorConfirm";
import { getUnlockStatus } from "@/lib/api";
import { usePolling } from "@/lib/hooks";

export default function OperatorPage() {
  const status = usePolling(getUnlockStatus, 5_000);
  return (
    <div>
      <h1 className="mb-4 text-lg">Operator access</h1>
      <OperatorConfirm status={status.data ?? null} onChange={status.refetch} action="unlock dashboard actions" elsewhere="" />
    </div>
  );
}
