import { useState } from 'react';
import NiceModal, { useModal } from '@ebay/nice-modal-react';
import { useTranslation } from 'react-i18next';
import { remoteIssuesApi, type JudgeTaskWithLlmResponse } from '@/lib/api';
import { defineModal, getErrorMessage } from '@/lib/modals';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { Button } from '@/components/ui/button';
import { Badge } from '@/components/ui/badge';
import { Label } from '@/components/ui/label';
import { Textarea } from '@/components/ui/textarea';

export interface LlmJudgeDraftIssueDialogProps {
  issueTitle: string;
  issueDescription: string | null;
}

function verdictLabel(verdict: JudgeTaskWithLlmResponse['verdict']): string {
  switch (verdict) {
    case 'pass':
      return 'Pass';
    case 'fail':
      return 'Fail';
    default:
      return 'Needs Review';
  }
}

function verdictClassName(
  verdict: JudgeTaskWithLlmResponse['verdict']
): string {
  switch (verdict) {
    case 'pass':
      return 'bg-green-600 text-white border-transparent';
    case 'fail':
      return 'bg-destructive text-destructive-foreground border-transparent';
    default:
      return 'bg-amber-500 text-white border-transparent';
  }
}

function ResultList({ title, items }: { title: string; items: string[] }) {
  if (items.length === 0) {
    return null;
  }

  return (
    <div className="space-y-1">
      <p className="text-xs font-medium text-muted-foreground">{title}</p>
      <ul className="list-disc pl-4 space-y-1">
        {items.map((item, index) => (
          <li key={`${title}-${index}`} className="text-sm leading-snug">
            {item}
          </li>
        ))}
      </ul>
    </div>
  );
}

const LlmJudgeDraftIssueDialogImpl =
  NiceModal.create<LlmJudgeDraftIssueDialogProps>(
    ({ issueTitle, issueDescription }) => {
      const modal = useModal();
      const { t } = useTranslation(['tasks', 'common']);
      const [expectedAnswer, setExpectedAnswer] = useState('');
      const [acpAnswer, setAcpAnswer] = useState('');
      const [isSubmitting, setIsSubmitting] = useState(false);
      const [error, setError] = useState<string | null>(null);
      const [result, setResult] = useState<JudgeTaskWithLlmResponse | null>(
        null
      );

      const canSubmit =
        issueTitle.trim().length > 0 &&
        expectedAnswer.trim().length > 0 &&
        acpAnswer.trim().length > 0 &&
        !isSubmitting;

      const handleClose = () => {
        modal.hide();
      };

      const handleJudge = async () => {
        if (!canSubmit) return;

        setIsSubmitting(true);
        setError(null);

        try {
          const response = await remoteIssuesApi.judgeDraftWithLlm({
            issue_title: issueTitle,
            issue_description: issueDescription,
            expected_answer: expectedAnswer,
            acp_answer: acpAnswer,
          });
          setResult(response);
        } catch (err) {
          setResult(null);
          setError(getErrorMessage(err));
        } finally {
          setIsSubmitting(false);
        }
      };

      return (
        <Dialog
          open={modal.visible}
          onOpenChange={(open) => !open && handleClose()}
        >
          <DialogContent className="sm:max-w-[680px]">
            <DialogHeader>
              <DialogTitle>{t('actionsMenu.llmJudge', 'LLM Judge')}</DialogTitle>
              <DialogDescription>
                {t(
                  'actionsMenu.llmJudgeDescription',
                  'Compare the expected answer with ACP output using OpenAI as the judge.'
                )}
              </DialogDescription>
            </DialogHeader>

            <div className="space-y-4">
              <div className="rounded-md border px-3 py-2 text-sm space-y-1">
                <p>
                  <span className="text-muted-foreground mr-2">Issue title:</span>
                  <span>{issueTitle}</span>
                </p>
                {issueDescription && (
                  <p className="text-muted-foreground line-clamp-3 whitespace-pre-wrap">
                    {issueDescription}
                  </p>
                )}
              </div>

              <div className="space-y-2">
                <Label htmlFor="llm-judge-expected">
                  {t('actionsMenu.expectedAnswer', 'Expected answer')}
                </Label>
                <Textarea
                  id="llm-judge-expected"
                  value={expectedAnswer}
                  onChange={(e) => {
                    setExpectedAnswer(e.target.value);
                    setResult(null);
                  }}
                  placeholder={t(
                    'actionsMenu.expectedAnswerPlaceholder',
                    'Describe what a correct ACP answer should contain.'
                  )}
                  className="min-h-[120px]"
                />
              </div>

              <div className="space-y-2">
                <Label htmlFor="llm-judge-acp">
                  {t('actionsMenu.acpAnswer', 'ACP answer')}
                </Label>
                <Textarea
                  id="llm-judge-acp"
                  value={acpAnswer}
                  onChange={(e) => {
                    setAcpAnswer(e.target.value);
                    setResult(null);
                  }}
                  placeholder={t(
                    'actionsMenu.acpAnswerPlaceholder',
                    'Paste ACP answer for this ticket.'
                  )}
                  className="min-h-[120px]"
                />
              </div>

              {error && <p className="text-sm text-destructive">{error}</p>}

              {result && (
                <div className="rounded-md border p-3 space-y-3 bg-secondary/30">
                  <div className="flex items-center gap-2 flex-wrap">
                    <Badge className={verdictClassName(result.verdict)}>
                      {verdictLabel(result.verdict)}
                    </Badge>
                    <span className="text-sm text-muted-foreground">
                      Score: {result.score}/100
                    </span>
                    <span className="text-sm text-muted-foreground">
                      Model: {result.model}
                    </span>
                  </div>
                  <p className="text-sm">{result.summary}</p>

                  <div className="grid gap-3 sm:grid-cols-3">
                    <ResultList
                      title={t('actionsMenu.matchedPoints', 'Matched')}
                      items={result.matched_points}
                    />
                    <ResultList
                      title={t('actionsMenu.missingPoints', 'Missing')}
                      items={result.missing_points}
                    />
                    <ResultList
                      title={t('actionsMenu.incorrectPoints', 'Incorrect')}
                      items={result.incorrect_points}
                    />
                  </div>
                </div>
              )}
            </div>

            <DialogFooter>
              <Button
                variant="outline"
                onClick={handleClose}
                disabled={isSubmitting}
              >
                {t('common:buttons.cancel')}
              </Button>
              <Button onClick={handleJudge} disabled={!canSubmit}>
                {isSubmitting
                  ? t('actionsMenu.judging', 'Judging...')
                  : t('actionsMenu.runLlmJudge', 'Run LLM Judge')}
              </Button>
            </DialogFooter>
          </DialogContent>
        </Dialog>
      );
    }
  );

export const LlmJudgeDraftIssueDialog = defineModal<
  LlmJudgeDraftIssueDialogProps,
  void
>(LlmJudgeDraftIssueDialogImpl);
